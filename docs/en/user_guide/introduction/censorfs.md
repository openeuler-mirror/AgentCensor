<div align="center">

<h1>CensorFS</h1>

<h3>A Branchable, Rollback-Capable, Recoverable File System for Multi-Agent Workloads</h3>

<p>
  <code>v0.1</code>
  · <code>openEuler 24.03</code>
  · <code>Linux 6.6 / 6.12</code>
  · <code>AArch64 / Kunpeng</code>
  · <code>Rust 1.82</code>
</p>

<p>
  <strong>Multi-Branch Exploration</strong> ·
  <strong>Versioned Commits</strong> ·
  <strong>Crash Governance</strong> ·
  <strong>FUSE Isolation</strong>
</p>

<p>
  <a href="#scenarios">Scenarios</a> ·
  <a href="#feature-list">Feature List</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#code-structure">Code Structure</a> ·
  <a href="#documentation">Full Documentation</a>
</p>

</div>

---

> **Keep explorations isolated from each other, keep commits fully traceable, and make crashes governable.**

CensorFS is a branch-based file system for multi-agent workloads. Multiple agents can create mutually isolated private views from the same stable version and explore, commit, or discard modifications within their own `/workspace`. Every publish generates an immutable `Generation`, and branches advance only through a numbered CAS `Branch Head`.

```text
                          ┌─ Agent A ─ Ticket A ─ Commit ─ Branch A
Stable Generation ───────┼─ Agent B ─ Ticket B ─ Abort
                          └─ Agent C ─ Ticket C ─ Commit ─ Branch C
                                                        │
                                      Merge / Rollback ─┘
```

| Entry Point | Applicable Scope |
|---|---|
| `censorfs` / `censorfs-*` | Operates the core engine through a Unix socket; suitable for feature demos, automated tests, and fault checks. |
| `censorfsd + censorfs-mounter` | Provides a real `/workspace` data plane for agents through FUSE and an independent mount namespace. |

The Parallel Worlds MVP of DeepSeek Harness is available as an installable bundle under [`integrations/deepseek-harness`](../../../../CensorFs/integrations/deepseek-harness/README.md): `/explore 3 <task>` starts three complete, isolated, runnable Harness worlds from the same Head, freezes the Candidates, validates them in read-only Views, and lets the user publish only the winner through CAS.

## Scenarios

CensorFS suits workloads that need to "let multiple agents explore freely while keeping results isolatable, auditable, and recoverable":

| Scenario | Capability Provided by CensorFS |
|---|---|
| Parallel multi-branch exploration | Multiple agents create independent Branches/Tickets from the same Generation, modify `/workspace` separately, and cannot see each other's uncommitted results. |
| Speculative execution and failed experiments | An agent can repeatedly create private explorations. If validation fails, abort the Ticket, and the stable branch content and Head remain unchanged. |
| Controlled result publishing | Solidify results through `Prepare -> Candidate -> Publish` and use Branch Head CAS to prevent concurrent commits from silently overwriting each other. |
| Multi-agent result aggregation | Use a three-way Merge with a common ancestor to merge modifications in different paths; when a conflict occurs, the target branch remains unchanged. |
| Version auditing and rollback | Each publish generates an immutable Generation; a published rollback creates a new Rollback Generation without rewriting history. |
| Crash governance | When the daemon restarts, it recovers the Journal, Head, Candidate, and Receipt. Open Tickets that were not prepared are safely aborted, and composite requests can be resumed idempotently. |
| Offline fault handling | After the daemon stops, use `censorfs-fsck` to check or perform provably safe repairs; if a safe repair is not possible, remain read-only. |
| Agent runtime isolation | Each agent uses an independent mount namespace, mounts only `/workspace`, and cannot directly access `.censorfs`. |

Typical applications include code generation and validation, data processing experiments, automated repair, parallel solution exploration by multiple agents on the same project, and long-running agent tasks that must preserve a complete change chain.

## Feature List

### Implemented

| Category | Implemented Feature |
|---|---|
| Branches and versions | Immutable Generation, fully ordered Manifest, independent Branch Head, `head_seq` CAS, and historical version reads and diff. |
| Private exploration | `Ticket Upper + Delta`, copy-up, Explore, Prepare, Commit, and Abort, plus content and inode isolation across multiple Views. |
| Publishing and rollback | `Prepare -> Candidate -> Publish`, publish Receipt, unpublished Abort, and published rollback that generates a new version. |
| Merge | Unique nearest common ancestor, per-path three-way Merge, two-parent Generation, ordered conflict report, and the `--check` check-only mode. |
| Crash recovery | Journal with sequence numbers and CRC32C, persistent request idempotency table, startup recovery, open Ticket cleanup, and recovery of missing Receipts and associations. |
| Metadata redundancy | Superblock and Branch Head use local A/B dual slots, and the newest valid slot is selected at startup. |
| Data integrity | BLAKE3 verification of Object, Manifest, and Generation, fixed-version little-endian encoding, atomic rename, and fsync of files and parent directories. |
| Offline inspection | Read-only checks and limited safe repairs with `censorfs-fsck`; no speculative repair is performed for corrupted Objects or indeterminable Heads. |
| Data plane | Testable `ViewEngine`, Linux FUSE adaptation, Ticket `direct_io`, and read-only stable, historical, and Candidate Views. |
| Isolation and security | Unix socket `SO_PEERCRED`, View ownership, `openat2` path constraints, independent mount namespace, and mounter privilege dropping. |
| File operations | Regular files, directories, read and write, truncate, chmod, utimens, rename, unlink, rmdir, readdir, and fsync. |
| Tools and tests | `censorfs-*` readable commands, fault injection, multi-branch/Merge/Abort/fsck scripts, and openEuler FUSE smoke scripts. |

### Not Yet Implemented

v0.1 does not yet support symlinks, hardlinks, xattr, ACL, device nodes, FIFO, socket, chown, shared writable mmap, line-level automatic text merging, online GC, cross-branch atomic commits, or online disk format upgrades. These limitations are explicit product boundaries and must not be bypassed for production use.

## Roadmap

The following are engineering directions. They do not represent implemented or stable external interfaces. Priority goes first to verifiable reliability and only then to capacity and throughput optimization.

### Phase 1: Production Hardening and Operability

- **Performance baseline and optimization**: Establish baselines for metadata-intensive workloads, large and small files, concurrent Views, Prepare/Publish, and recovery time; then optimize path lock granularity, Manifest construction, Object read and write, caching, Journal batching, and the number of fsync calls.
- **GC**: Implement reachability analysis starting from all Branch Heads, Candidates, Receipts, and retention policies. First provide a report-only mode, then use multi-stage reclamation with marking, quarantine, and delayed deletion to avoid contention with concurrent publishing.
- **Superblock backup and recovery**: The current A/B dual slots address only single-slot corruption and interrupted writes within an instance. Later work adds independent backup copies, verifiable export, recovery drills, and disaster recovery tools.
- **Continuous integrity inspection**: Scrub Generations, Manifests, Objects, and references in the background or offline, with rate-limited BLAKE3 re-verification, bad object location, and health reports.
- **File system hardening**: Add power-loss and write cache tests, fuzz testing, system call fault injection, handling for full disk, read-only, and media errors, plus SELinux policies, seccomp, capability minimization, and security auditing.
- **Resource governance and observability**: Add quotas for the number and capacity of Branches, Tickets, and Objects, concurrency and request rate limiting, runtime metrics, recovery state, GC state, slow operation logs, and alarm interfaces.

### Phase 2: Scale and Performance Features

- **Incremental Manifest**: Evaluate Merkle and chunked Manifests, incremental Diff, and incremental Prepare to avoid rewriting the complete Manifest on every commit of a large directory tree.
- **Large file optimization**: Chunked Objects, sparse files, sequential read prefetching, zero-copy paths, and reflink to accelerate copy-up where XFS/ext4 capabilities allow.
- **Content addressing and deduplication**: Add content-addressed indexes, cross-Generation Object deduplication, and safe reference counting without changing reference integrity or recovery semantics.
- **Caching and parallel I/O**: Add controlled page cache and metadata cache for stable read-only Views and improve parallel Prepare/Publish across Branches while preserving single-Branch CAS ordering.
- **Indexes and queries**: Add Generation graph indexes, fast common ancestor queries, path history, audit queries, and large-scale Branch enumeration.

### Phase 3: Advanced Versioning and Collaboration

- **Advanced Merge**: Pluggable text and structured merge drivers, conflict workspaces, rename awareness, and manual confirmation flows. Automatic resolution must remain auditable and replayable.
- **Atomic Branch Set**: Design a multi-branch atomic publishing protocol for scenarios that genuinely need it, instead of implicitly extending the current single-Branch CAS into a pseudo-atomic operation.
- **Signing and trusted versions**: Generation/Receipt signing, policy-based publish approval, key rotation, and verifiable audit chains.
- **Backup, replication, and disaster recovery**: Consistent snapshots, incremental export and import, remote Object replication, recovery point verification, and cross-machine disaster recovery.
- **Online upgrade**: Disk format migration with rollback protection, daemon upgrade, and FUSE session lifecycle governance.
- **More complete Linux semantics**: Support xattr, ACL, controlled symlink and hardlink, quotas, and more complete mmap semantics as needed once the security model is clear.
- **Multi-architecture delivery**: Add x86-64 builds, distribution packages, a compatibility matrix, and continuous integration while keeping the disk format compatible.

## Supported Platforms

The official build targets are as follows:

| Item | Requirement |
|---|---|
| Server | Kunpeng or another AArch64 server |
| Operating system | openEuler 24.03 LTS |
| Kernel | Linux 6.6 or 6.12; the minimum requirement is 6.6 |
| Rust | 1.82.0, pinned by `rust-toolchain.toml` |
| Persistent directory | The same local XFS or ext4 file system |
| FUSE data plane | Kernel FUSE, `/dev/fuse`, and `fuse3` user-space tools |

NFS, CIFS, OverlayFS, tmpfs, and FUSE file systems cannot be used as production persistent directories. Disk records use fixed-width little-endian encoding and do not depend on CPU memory layout, so AArch64 and x86-64 can read the same data format; however, executables still need to be compiled separately for each architecture.

## One-Command Build

Run the following in the source root on an openEuler 24.03 AArch64 server:

```bash
bash scripts/build-openeuler-aarch64.sh --install-deps
```

The script:

1. Checks for AArch64, openEuler, and a Linux 6.6 or later kernel.
2. Installs dependencies such as GCC, build tools, FUSE, and `jq` with `dnf`.
3. Installs and pins Rust 1.82.0.
4. Performs a release build using `Cargo.lock`.
5. Creates symlinks in `target/release` for all `censorfs-*` commands that point to the same `censorfs` binary.

Build artifacts are located in `target/release/`:

```text
censorfs
censorfsd
censorfsctl
censorfs-mounter
censorfs-init -> censorfs
censorfs-info -> censorfs
...all other censorfs-* commands also point to censorfs
```

Running the complete test suite requires a temporary directory on local XFS/ext4:

```bash
mkdir -p /data/censorfs-test-tmp
CENSORFS_TEST_TMPDIR=/data/censorfs-test-tmp \
  bash scripts/build-openeuler-aarch64.sh --with-tests
```

For complete dependency information, offline builds, and deployment checks, see [openEuler Kunpeng Build and Deployment](../../../../CensorFs/docs/OPENEULER_AARCH64.md).

## Quick Start

The following example uses only the readable command set and does not create a FUSE mount. Place `/data/censorfs-demo` on a local XFS or ext4 file system.

```bash
export PATH="$PWD/target/release:$PATH"
export CENSORFS_DEMO_ROOT=/data/censorfs-demo
export CENSORFS_STORAGE_ROOT="$CENSORFS_DEMO_ROOT/.censorfs"
export CENSORFS_SOCKET="$CENSORFS_DEMO_ROOT/control.sock"

mkdir -p "$CENSORFS_DEMO_ROOT/import"
printf 'hello from base\n' >"$CENSORFS_DEMO_ROOT/import/hello.txt"

censorfs-init --import-root "$CENSORFS_DEMO_ROOT/import" --branch main
censorfs-daemon >"$CENSORFS_DEMO_ROOT/daemon.log" 2>&1 &
CENSORFS_DAEMON_PID=$!

for _ in $(seq 1 100); do
  [[ -S "$CENSORFS_SOCKET" ]] && break
  sleep 0.05
done

censorfs-info
censorfs-branch-create agent-a --from main
ticket=$(censorfs-explore agent-a --id-only)
censorfs-write --ticket "$ticket" /hello.txt --text 'hello from agent-a'
censorfs-cat --ticket "$ticket" /hello.txt
censorfs-commit "$ticket" --message 'agent-a result'
censorfs-head agent-a
```

`censorfs info` depends on a running daemon. If `IoError: No such file or directory` occurs, first check whether `CENSORFS_SOCKET` matches the path used by the daemon and whether the socket exists. For the complete startup order and examples of every command, see the [CensorFS Command Manual](../../../../CensorFs/docs/CENSORFS_CLI_GUIDE.md).

Stop this sample daemon when testing is finished:

```bash
kill "$CENSORFS_DAEMON_PID"
wait "$CENSORFS_DAEMON_PID" 2>/dev/null || true
```

The readable commands do not create a FUSE mount, so `/workspace` does not need to be unmounted.

## Program Responsibilities

| Program | Responsibility |
|---|---|
| `censorfs` | User-facing multi-call command; `censorfs ls` is equivalent to `censorfs-ls`. |
| `censorfsd` | Exclusive persistent instance, responsible for recovery, the state machine, the control protocol, and all FUSE sessions. |
| `censorfsctl` | Unprivileged low-level debugging client that calls the daemon over a Unix socket. |
| `censorfs-mounter` | Short-lived privileged helper that creates the mount namespace, mounts `/workspace`, drops privileges, and executes the agent. |

The three low-level programs share `censorfs-core`, and there is no duplicate file system implementation. The mounter exists separately to isolate the namespace lifecycle and the privilege boundary; merging it into the daemon would make the daemon enter the agent namespace and expand the privilege and fault impact scope.

## Code Structure

```text
.
├── api/censorfs.proto               # Length-prefixed Protobuf control protocol
├── cmd/
│   ├── censorfs/                   # Readable multi-call command
│   ├── censorfsd/                   # Core daemon
│   ├── censorfsctl/                 # Low-level control client
│   └── censorfs-mounter/            # Namespace/FUSE privileged helper
├── crates/censorfs-core/src/
│   ├── model.rs, ids.rs            # Persistent model, state enums, and strongly typed IDs
│   ├── codec.rs, persist.rs        # Disk encoding, verification, and atomic persistence
│   ├── store.rs, branch.rs         # Object storage, Ticket, publish, rollback, and Merge
│   ├── upper.rs, viewfs.rs         # Upper/Delta and the testable ViewEngine
│   ├── fuse_adapter.rs             # Linux FUSE adaptation layer
│   ├── control.rs                  # Unix socket RPC, credentials, and idempotent requests
│   ├── namespace.rs                # Mount namespace and privilege dropping
│   ├── fsck.rs                     # Offline consistency checks and safe repairs
│   └── fault.rs                    # Persistence boundary fault injection
├── deploy/systemd/                 # systemd service examples
├── docs/                           # Architecture, disk format, command, and deployment docs
├── scripts/                        # Build, demo, and real FUSE tests
└── vendor/fuser/                   # Pinned FUSE Rust adaptation library
```

The core library is layered into "disk and state machine" and "view and Linux adaptation". `ViewEngine` does not depend on a real mount and can cover versioning and isolation semantics in unit and integration tests; `fuse_adapter` and `namespace` are only responsible for connecting the same semantics to the Linux data plane.

## Verification

Core tests:

```bash
mkdir -p /data/censorfs-test-tmp
TMPDIR=/data/censorfs-test-tmp \
  cargo +1.82.0 test --workspace --all-targets --locked
```

The real FUSE and mount namespace smoke tests require root, `/dev/fuse`, and `jq`, and the test parent directory must be on local XFS/ext4:

```bash
sudo CENSORFS_TEST_PARENT=/data bash scripts/openeuler-real-smoke.sh
```

Readable scenario demos:

```bash
export PATH="$PWD/target/release:$PATH"
CENSORFS_DEMO_PARENT=/data bash scripts/demo-two-branch-isolation.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-merge.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-abort.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-crash-fsck.sh
```

## Documentation

- [CensorFS Command Manual](../../../../CensorFs/docs/CENSORFS_CLI_GUIDE.md): Initialization, daemon, branches, exploration, commit, merge, fsck, and troubleshooting.
- [openEuler Kunpeng Build and Deployment](../../../../CensorFs/docs/OPENEULER_AARCH64.md): Dependencies, one-command/manual/offline builds, pre-run checks, and real FUSE verification.
- [Architecture Description](../../../../CensorFs/docs/ARCHITECTURE.md): Object model, publishing, Merge, recovery, view isolation, and trust boundaries.
- [Disk Format](../../../../CensorFs/docs/ON_DISK_FORMAT.md): Record encoding, directory layout, atomic writes, and compatibility rules.

## Production Boundaries

CensorFS fault injection tests cover system call persistence boundaries but cannot replace physical power loss, media errors, write cache, and long-running FUSE stress tests on the target hardware. Before production use, complete these validations on the target model, target kernel, and actual data disks, and configure backup, capacity monitoring, and access control for `.censorfs`.

The MVP does not provide online Candidate GC. Unadopted Candidates are logically aborted, but object space growth and cgroup remnants must be included in O&M monitoring. The `/censorfs-doctor` command in DeepSeek Harness is a read-only diagnostic entry point, and disk capacity plus cgroup v2 delegation and remnants should be continuously collected by platform monitoring.
