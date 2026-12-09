# CensorGuard

CensorGuard is a Linux process-level security enforcement system based on eBPF LSM:

- Rust: strict policy compilation, DNS, PID domain lifecycle, transactional hot reload, control, and auditing.
- C: the eBPF LSM/tracepoint kernel data plane.
- libbpf C shim: confines all unsafe and kernel fd operations to a single crate.

## Core Runtime Model

```text
YAML -> Rust typed snapshot -> inactive policy bank
                              -> one active_bank switch
tgid -> domain/logical slot -> active bank inner maps
syscall -> LSM/tracepoint -> allow or -EPERM -> ringbuf audit
```

Each bank has 64 slots, where slot 0 is the global baseline and 1..63 are domains. The active bank is switched in a single operation only after all 10 policy dimensions have been written, so a failed reload does not create a window where some rules are new and others are still old.

The policy file schema consists of root-level `rules` (global baseline), optional `groups` (named rule groups), and `domains` (domain-to-group bindings). Each line declares allow/deny and optional auditing directly:

```yaml
rules:
  - file deny+audit /etc/shadow
  - file deny+audit /root/.ssh
  - exec deny /usr/bin/nc
```

`enable_*`/`audit_*` are no longer written into the policy file; they are runtime switches adjusted through `censorguardctl set` (or RPC v2 `set_switches`). All enable switches are on by default and all audit switches are off by default; a daemon restart restores the defaults, and a reload keeps the current values. When any audit switch is on, all ALLOW events of that class are reported, the `+audit` marker on an individual rule always takes effect, and DENY events are always recorded.

A dynamically linked program may produce multiple `FILE ALLOW` events (reads by the dynamic loader, `libc`, locales, and configuration files). These represent file open checkpoints, not the execution of multiple executables. To view only execution events, filter with `censorguard-audit launch --kind 2`.

## Build

```bash
./scripts/check-env.sh
make bpf
cargo build --workspace --offline
cargo test --workspace --offline
```

Starting the daemon requires root, BTF, BPF LSM, and libbpf:

```bash
sudo target/debug/censorguardd launch \
  --bpf-object bpf/enforce.bpf.o
```

Common control commands:

```bash
censorguardctl --policy config/base.yaml --domain lab-agent
censorguardctl --policy config/base.yaml --pid PID
censorguard-audit launch
```

Minimal startup verification for 0.5.0:

```bash
cargo build --workspace --release --offline
make bpf
sudo ./scripts/test/startup-test.sh
```

## Verification

Complete root integration:

```bash
make integration
```

Current coverage includes file read/write/delete/rename/chmod; link/symlink/mkdir/rmdir/mknod; chown/xattr/ACL; read/write/ftruncate/mmap/mprotect on pre-opened fds; command- and argument-level exec; multi-domain isolation; execveat with absolute, relative, and AT_EMPTY_PATH forms and executable alias identity interception; IPv4/IPv6 static networking and A/AAAA DNS; reload/bind/SIGHUP/rollback; inner-map sharing; PID generation/fork/draining; 256-child PID churn; tracking map full-load pending degradation; DNS periodic changes and stale cache; 16-level directory inheritance and fail-closed behavior for extremely deep directories; complete guardian hooks; non-root authorization; three-layer event drop pressure; global audit switches and rule-level `+audit` ALLOW auditing; 16-thread 480,000-operation file stress; and graceful shutdown.

## Installation and systemd

```bash
make all
sudo make install-files
sudo systemd-sysusers /usr/lib/sysusers.d/censorguard.conf
sudo systemd-tmpfiles --create /usr/lib/tmpfiles.d/censorguard.conf
sudo systemctl daemon-reload
sudo systemctl enable --now censorguardd.service
```

`make package` generates a deterministic tar.gz and SHA-256. Policy files are published on demand by ctl; the socket is `0660 root:censorguard`, and group members are still subject to SO_PEERCRED authorization.

## DSH Global Protection (Whole-Tree Wrapping Mode)

DeepSeek Harness (DSH) integration has been upgraded from the previous "per-child-process protection" (replacing `ctx.subprocess` and prepending launcher argv) to **whole-tree wrapping**: when the DSH main process starts, the first activated Bootstrap plugin calls `attach_self` through `dsh.sock` (the PID is taken from SO_PEERCRED and cannot be forged), and the daemon registers that process as the tracking root. From then on, the entire process tree (automatic inheritance through fork plus a pending degradation layer) is under eBPF LSM enforcement, and child processes that bypass every plugin channel cannot escape. If attach does not succeed, the plugin switches to the degraded state, DSH starts as usual and indicates in the WebUI that protection is not enabled, and the background retry recovers automatically once the daemon is ready (non-blocking by default; `blockOnFailure: true` in `cordis.patch.yml` restores fail-closed behavior, in which case the `censorguardReady` dependency gate keeps key DSH entry points out of Ready).

There are three channels:

- Self-service channel: Bootstrap → `dsh.sock` (0666) `attach_self`/`status_self`/`tree_self`, with a 5s heartbeat comparing boot_id; a daemon restart triggers re-attach.
- Delegation channel: Host plugin → `censorguard-grpc` (127.0.0.1:50051, unprivileged; the daemon never listens on the network) → `ui.sock` (0666) for reading and writing allowlisted group policies and toggling runtime switches. Under a systemd deployment, the daemon uses `--spawn-grpc` to spawn and supervise this adapter automatically (restart 1s after a crash, TERM→KILL reclamation when the daemon exits), so no separate grpc unit is needed; for manual deployment you can also run `sudo censorguard-grpc` separately.
- Event channel: `events.sock` → gRPC stream → Host bounded cache → Client long polling. Events carry a monotonic `sequence` (starting from 1), `daemon_boot_id`, and `dropped_before`.

The plugin is located in `plugins/dsh-censorguard/` (a single package `@censorguard/dsh` with five internal modules, runtime / bootstrap / host / ui / client, plus the cordis.patch.yml patch layer). To install:

```bash
dsh plugin --profile web add plugins/dsh-censorguard   # Load into the DSH profile
```

The default DSH policy group `config/policy.dsh-default.yaml` (blocklist-style, so that DSH can still start) is pushed by root, and ordinary DSH users bind to it through the self-service attach. For details, see the [DSH Plugin Guide](../../../../CensorGuard/docs/DSH插件指南.md).

The following have been executed and passed locally with Rust formatting and the strict Clippy gate:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline -- -D warnings
```

## Directory Layout

```text
bpf/                         C eBPF LSM data plane
config/                      Example policies (including the DSH default group policy.dsh-default.yaml)
crates/censorguard-common  C ABI and JSON-lines protocol
crates/censorguard-policy  YAML, file, exec, IPv4/IPv6, and A/AAAA DNS compilation
crates/censorguard-kernel  The only unsafe/libbpf boundary
crates/censorguard-daemon  Privileged daemon, PID domain, hot reload, and role socket ACL
crates/censorguardctl      Control client
crates/censorguard-audit   Audit client
crates/censorguard-grpc    Unprivileged gRPC adapter (127.0.0.1:50051 → ui.sock/events.sock)
api/                         gRPC contract censorguard.v1
plugins/dsh-censorguard    DSH whole-tree wrapping plugin (runtime/bootstrap/host/client + bundle)
scripts/                     Build/package/DSH O&M scripts
scripts/test/                Repeatable root integration tests and DSH acceptance scripts
packaging/                   systemd, sysusers, tmpfiles configuration
docs/                        Architecture, migration, and verification documents
```

## Documentation

- [Build Guide](../../../../CensorGuard/docs/构建指南.md): Building all components from source and offline packaging.
- [User Manual](../../../../CensorGuard/docs/使用手册.md): Core concepts, policy authoring, runtime switches, observability, and troubleshooting.
- [DSH Plugin Guide](../../../../CensorGuard/docs/DSH插件指南.md): Architecture, installation, and usage of the DSH whole-tree wrapping plugin.

IPv6 rule example:

```yaml
rules:
  - net deny 2001:db8::/32
  - net allow+audit [::1]:443
  - net deny api.example.com:8443
```

A bare IPv6/CIDR denotes a rule without a port; when a port is included, you must use `[IPv6/CIDR]:PORT` to avoid colon ambiguity.

For a more complete manual experiment policy, see [`config/standard-dev.yaml`](../../../../CensorGuard/config/standard-dev.yaml), which contains unified file, command, and IPv4/IPv6 network rules. For PID binding and auditing steps, see the [User Manual](../../../../CensorGuard/docs/使用手册.md).
