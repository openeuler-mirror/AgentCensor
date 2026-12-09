# User Manual

This document is the system user manual for CensorGuard. It covers core concepts, policy authoring, startup configuration switches, process management, policy hot reload, observability, and troubleshooting. For building and installing, see CensorGuard/docs.

## 1. Core Concepts

**Scope model**: the policy engine is based on eBPF LSM plus a self-built PID tree. **Only managed processes and all of their descendants are constrained by policy**; every other process in the system is completely unaffected. Child processes created by fork automatically inherit the domain they belong to. `spawn` sets a barrier before the target execs; `attach` brings an existing process under management and automatically scans its existing descendants, without retroactively covering operations that completed before it was managed.

**Domains and policy groups**: every controlled process belongs to a domain; a domain can be bound to multiple policy groups. The effective constraint is the base `rules` plus all bound groups. The base and each group are evaluated independently, and a deny in any layer rejects; an allow in another layer cannot cancel that rejection. Groups can be hot reloaded, while the base and daemon settings are read-only at startup.

**Switches and auditing**: `daemon.enable_*` defaults to all enabled, and disabling a dimension allows that dimension through. DENY is reported by default; ALLOW is enabled by the `+audit` rule suffix or by `daemon.audit_*`.

**Runtime model**:

```text
YAML -> Rust typed snapshot -> inactive policy bank
                              -> one active_bank switch
tgid -> domain/logical slot -> active bank inner maps
syscall -> LSM/tracepoint -> allow or -EPERM -> ringbuf audit
```

## 2. Components and Binaries

| Binary | Role |
|---|---|
| `censorguardd` | Daemon: loads eBPF, maintains process tree domains, and enforces policies (root) |
| `censorguardctl` | Control entry point: policy publishing, domain binding, process management, status checks, and auditing |
| `censorguard-grpc` | Delegated gRPC adapter: 127.0.0.1:50051 → ui.sock/events.sock, used by the DeepSeek Harness (DSH) plugin |

The daemon exposes five Unix sockets, each with a role ACL (SO_PEERCRED authentication):

| Socket | Default Path | Role | Purpose |
|---|---|---|---|
| ctl.sock | `/run/censorguard/ctl.sock` | Admin | root-level policy management, domain binding, and takeover |
| events.sock | `/run/censorguard/events.sock` | Audit | Event stream subscription |
| launch.sock | `/run/censorguard/launch.sock` | Launcher | Start commands with a domain identity |
| dsh.sock | `/run/censorguard/dsh.sock` | dsh | DSH self-service attach (ordinary users) |
| ui.sock | `/run/censorguard/ui.sock` | ui | DSH delegation surface: read/write of allowlisted group policies, read-only configuration |

The daemon never listens on a network port; the gRPC adapter binds only to 127.0.0.1.

## 3. Policy Configuration (One-Line Format, the Only Valid Format)

The startup configuration and subsequent group policies are two independent kinds of file.

**Startup configuration `base.yaml`** accepts only the two top-level keys `daemon` and `rules`. `daemon` holds paths, permissions, component settings, and switches, and `rules` is the baseline shared by all controlled domains. For example:

```yaml
daemon:
  bpf_object: /usr/lib/censorguard/enforce.bpf.o
  state_dir: /var/lib/censorguard
  enable_file: true
  enable_exec: true
  enable_net: true
  audit_file: true
  audit_exec: true
  audit_net: true
rules:
  - file deny+audit /etc/shadow
  - exec deny /usr/bin/nc
```

Other daemon fields take their default values; for complete installation examples see `config/base.yaml` and the [Command Manual](../../../../CensorGuard/docs/命令手册.md). The startup configuration file must exist, and unknown fields are strictly rejected. Editing the baseline or daemon configuration while running has no effect; it requires a full restart with `censorguardd reload`.

**Additional group files** accept only a single `rules` field. For example, `web.yaml`:

```yaml
rules:
  - net deny 0.0.0.0/0
  - net allow api.github.com:443
```

Publish it with `policy apply --policy web --file web.yaml`, and then add it to a domain with `bind`. It is logically layered on top of the baseline, and the file is not embedded into base.yaml. A shared YAML no longer accepts `groups` or `domains`; group names and bindings are managed by separate commands. The same group can be bound to multiple domains, and the same domain can be bound to multiple groups. The baseline `__base__` cannot be modified or deleted through the group management commands.

### 3.1 Rule Syntax

Use `file` first for protected directories and data; `exec` argument rules match only an explicit token prefix. For rule selection, equivalent options, and wildcard boundaries, see [Policy Authoring and Protection Scope](../../../../CensorGuard/docs/策略编写与保护范围.md).

One-line form: `file|exec|net action target [mask]`

All of the following examples show **single-line entries** inside a `rules:` list (rule syntax does not depend on where the rule appears): the syntax of rule lines is exactly the same in the baseline file and in standalone group files; the two are distinguished by how they are published and by their lifecycle.

- **Action**: `allow`, `deny`, `allow+audit`, `deny+audit` (`+audit` means that ALLOW hits are reported too; DENY is always reported).
- **file mask** is optional: `none` (the default, all operations), `ro`, `rw`, `noattr`, `[read,write,delete,rename,attr]`.
- **exec targets** can carry an argument prefix: `exec deny /usr/bin/git push` intercepts only the push subcommand.
- **net** supports IPv4/IPv6 addresses, CIDR, ports, and domain names (domain names are expanded through DNS by the daemon and refreshed periodically).

```yaml
rules:
  - file deny+audit /var/lib/censorguard [write,delete,rename]
  - exec deny+audit /usr/bin/rm -rf /
  - net deny 2001:db8::/32                 # Bare IPv6/CIDR without a port
  - net allow+audit [::1]:443              # With a port it must be [IPv6/CIDR]:PORT
  - net deny api.example.com:8443          # Domain rule; DNS is expanded automatically
```

### 3.2 Inode and Path Fallback

File/exec rules are preferentially resolved to an **inode** at compile time. A file rule also retains the normalized path string of the same YAML rule, and the kernel looks up `(dev, ino)` first; only when the inode does not match does it fall back to the path string. These are not two independent rules, and a hit on the inode lookup does not cause the other rule to be missed.

The path fallback covers the short-term case of files created or recreated after the policy was loaded: the inode of the new file does not yet appear in the loaded inode map, but the path is still the same as the original rule. If you need to restore full inode identity and audit information after the target file is recreated, group rules can be republished with `policy apply`, whereas baseline rules require a daemon restart. When a rule "does not take effect", first use `status` to confirm the normalized policy, and then check whether the target file has been recreated.

### 3.3 Execution, Network, and Startup Boundaries

**exec argument collection.** Argument rules first stash `argv[1..3]` at `sys_enter_execve`/`sys_enter_execveat`, and are then checked by `bprm_check_security`. For example:

```yaml
rules:
  - exec deny /usr/bin/git push
```

When `/usr/bin/git push origin main` is executed, if reading the user arguments fails, the argument scratch map is unavailable, or the stash map update fails, `bprm_check_security` records the failure and rejects that execution. An argument collection failure affects only the current executable that has argument rules; the same applies when the matching scratch map is unavailable. Other executables keep the original command check and default-allow semantics. Rule tokens are at most 255 bytes, and a token longer than that at runtime is not equal to a shorter complete rule token, while a later long argument also cannot bypass an already matched deny prefix. The raw argv cache for scripts is kept until the interpreter check completes, and is then cleaned up when exec succeeds or the thread exits; the cache of a failed exec is replaced by the next exec entry. Audit display is still subject to the same 255-byte-per-token length limit. A rule has at most 4 tokens including the executable path; lengths are counted in UTF-8 bytes. The 255 here is a project limit and must not be confused with the different limits Linux places on a single file name, a full path, a single argv element, or the total argument size. Rules over the limit report an explicit error and are never silently truncated.

**Network scope.** IPv4/IPv6 outbound connections, local binds, UDP sends with a target, and sends/receives on connected sockets are checked by `socket_connect`, `socket_bind`, and `socket_sendmsg`/`socket_recvmsg` respectively. A connected send without `msg_name` reads the remote address from the socket and re-evaluates it against the current policy. TCP inbound is checked at `inet_conn_request` for the remote IP and source port; a rejected request is dropped and the client usually times out, rather than having the server's accept return EPERM. Connections already queued, or established before attach, may still be accepted, but subsequent send/recv in the controlled process checks the current remote rules.

`listen`/`accept` registers the inode→scope identity of the listening socket; attach, self-registration, and reconciliation backfill existing fds, and close cleans up through the inode release hook. After a full reload restart, they must be re-registered; a group policy hot reload does not require that. These checks happen at the socket operation/handshake point and are still not equivalent to a packet-level firewall; unconnected UDP receive is not filtered here by packet source address, and bypass transfers such as sendfile/splice are not proven to be covered by the send/recv probes in this round.

The baseline and each bound group query port-qualified rules separately, falling back to address rules without a port when nothing matches; if the rule selected by any layer is a deny, the operation is rejected. A port-qualified allow in a group cannot bypass a CIDR deny in the baseline or in another group. Within the same layer, port-qualified rules take precedence, and addresses are matched by longest prefix. When no rule matches, the default is to allow.

**allow semantics.** A file `allow` is not an allowlist switch and does not clear existing denies on a directory, inode, or path; file policy allows by default, and `allow+audit` is mainly used for audit hits. A network `allow` participates in the connect decision, but only under its own query priority and the deny/allow merging rules. When you need default-deny, explicitly configure network denies that cover a sufficient scope, then configure the more specific port exceptions, and verify the actual precedence with integration tests.

**Startup performance.** The current startup tests validate only that the daemon outputs `[READY]` and that basic interception works; they do not prove that daemon startup or each hook reaches microsecond latency. Startup includes loading the BPF object, attaching hooks, populating policy maps, and starting several services; the file hot path may also traverse ancestor directories. A microsecond-level goal must be measured for startup time, common file operation latency, deep-directory path latency, and high-concurrency throughput separately on the target kernel, BTF, CPU, and policy scale; it cannot be inferred from source structure alone.

For complete examples see `config/base.yaml`, `config/standard-dev.yaml`, `config/high-priv.yaml`, and `config/policy.dsh-default.yaml` (the DSH default group).

## 4. Daemon Switches

`enable_file/enable_exec/enable_net` default to true, and `audit_file/audit_exec/audit_net` default to false; all of them live in the **daemon section** of `base.yaml`, not in the rules field. The repository's `config/base.yaml` explicitly sets all three audit switches to true; existing installation configurations are preserved on upgrade, so what `status` shows as the Base policy path and its contents is authoritative.

To enable file ALLOW auditing, change `daemon.audit_file` to true and then run:

```bash
sudo censorguardd reload --config /etc/censorguard/base.yaml
sudo censorguardctl status
```

Saving the YAML alone does not update the switches of the running instance; `status` shows the values the current instance has loaded. When the service is stopped, use `sudo systemctl start censorguardd.service`; reload requires a running instance. Atomic replacement of the configuration file changing its inode does not prevent reload from reading it again; inode-priority matching applies to the target files inside rules. A group policy YAML is a snapshot of its content at publish time, so after editing it you must run `policy apply --policy GROUP --file FILE` again.

Auditing targets managed process trees; with `Managed 0 processes`, activity in an ordinary shell produces no controlled-process audit events. First run `sudo censorguardctl audit` in one terminal, then start a probe with `censorguardctl spawn` in another terminal, or attach DSH, to observe the corresponding events. Enabling full ALLOW auditing increases the event volume; to audit only a specific rule, use `allow+audit`. When enable is false, the corresponding dimension is allowed through. the control client no longer provides a `set` command, and neither DSH/gRPC nor the legacy RPC can hot-write these switches.

## 5. Starting the Daemon

### 5.1 Manual Method (Testing/Debugging)

```bash
sudo censorguardd launch --config /etc/censorguard/base.yaml
```

`launch` is the only startup command. Every startup reads the baseline and daemon settings from the current configuration; when a persisted `current` exists, it restores the groups and domain bindings of that state directory. Private revision snapshots are not used as public startup YAML. The configuration file must exist; switching state_dir uses a different set of state. PID registrations are not restored.

All socket, BPF, state directory, permission, and gRPC settings are written in the `daemon` section of the configuration file. For testing you can use `--duration N` to exit automatically, and `--check-config` only validates the configuration.

A manual launch runs in the foreground and exits normally on Ctrl+C. It can also be controlled from another terminal:

```bash
sudo censorguardd reload --config /etc/censorguard/base.yaml
sudo censorguardd stop --config /etc/censorguard/base.yaml
censorguardd --version
```

`reload` requires a running instance and waits for the new boot ID and readiness for at most 30 seconds; stop waits for the instance to exit and reaps the managed gRPC, keeping the policy snapshot. After stopping you must start again with launch; reload does not start anything. The configuration path given to reload must match the one used at startup. If it returns a timeout, check the logs to confirm the final state.

Do not start another launch with the same set of paths while systemd is already running. 0.5.0 checks the instance lock, active sockets, and gRPC port before loading BPF, so that a duplicate startup cannot overwrite the interfaces; leftover lock files do not need to be deleted manually. If the gRPC port is occupied, check `sudo ss -ltnp 'sport = :50051'` and `sudo systemctl status censorguardd.service`. You can stop the service first and then debug manually, or give the test instance separate sockets, state_dir, and grpc_listen. READY is printed only after the gRPC listener has actually succeeded.

### 5.2 systemd Method (Recommended for Production)

```bash
sudo systemctl enable --now censorguardd.service
sudo systemctl status censorguardd        # The instance is ready when [READY] appears in the log
```

The unit uses `daemon.spawn_grpc` from the configuration: the daemon automatically forks and supervises the gRPC adapter (127.0.0.1:50051), so the DSH plugin can connect with no additional configuration. The state directory is `/var/lib/censorguard` (policy revision snapshots, restored across restarts).

To stop the service but keep it enabled at boot, use `sudo systemctl stop censorguardd.service`. To stop it and disable it at boot, use `sudo systemctl disable --now censorguardd.service`; there is no `unenable` subcommand. These only manage that unit and cannot stop an instance started manually in another terminal.

`systemctl start` runs the launch from the unit, and systemd takes care of background execution, logging, and restart on failure. `systemctl restart` stops and then starts; the current unit's `systemctl reload` sends SIGHUP, which the daemon turns into a full restart. `systemctl daemon-reload` only re-reads the unit and does not apply any policy. The service uses `/etc/censorguard/base.yaml` by default and does not automatically adopt the configuration in the source directory.

## 6. Managing Processes

```bash
# Push the group and bind the domain first, then start or attach processes
sudo censorguardctl policy apply --policy web --file /path/to/group.yaml
sudo censorguardctl bind --domain dsh-web --policy web

# Start a command inside the domain (with an execution barrier)
sudo censorguardctl spawn --domain dsh-web -- curl https://example.com

# Bring an already running process under management (existing descendants are backfilled automatically)
sudo censorguardctl attach --pid 12345 --domain dsh-web
```

`spawn` transparently exits with the child's exit code (a child `exit 3` → ctl exit code 3; rejected by policy → non-zero). Cross-UID attach requires root.

After management, the entire process tree (automatic inheritance through fork plus a pending degradation layer) is under eBPF LSM enforcement, and child processes that are not started through any plugin channel cannot escape.

## 7. Group Hot Reload, Binding, and Daemon Restarts

```bash
# Validate and then publish a group; the group file contains only rules
sudo censorguardctl policy apply --policy web --file web.yaml --dry-run
sudo censorguardctl policy apply --policy web --file web.yaml

# Append a second group; a repeated bind does not add a member twice
sudo censorguardctl policy apply --policy extra --file extra.yaml
sudo censorguardctl bind --domain dsh-web --policy extra

# Remove only extra, keeping web and the base
sudo censorguardctl remove --domain dsh-web --policy extra
# Delete a published group only after no published or active domain references it
sudo censorguardctl policy remove --policy extra

# Remove the last additional group; the domain is still constrained by the base
sudo censorguardctl remove --domain dsh-web --policy web
```

`apply` with the same name replaces the whole group, and every referencing domain uses the new rules automatically without re-binding; `rules: []` clears the group contents while keeping the group identity and its bindings. When switching to a new group name, publish and bind the new group first, then remove the old one. The CLI does not offer `--expected-revision`; DSH passes the edited revision over gRPC, and the daemon checks that revision inside the update lock, rejecting a submission that was superseded by another request after validation. Groups and bindings are stored in `state_dir/revisions/` and restored on restart; the original YAML is never written back. Public groups and multi-group combinations together occupy at most 63 non-base effective slots, and updates beyond that capacity are rejected.

After modifying the baseline or daemon settings, perform a full restart:

```bash
sudo censorguardd launch --config /etc/censorguard/base.yaml --check-config
sudo censorguardd reload --config /etc/censorguard/base.yaml
# The systemd SIGHUP reload also performs a full restart
sudo systemctl reload censorguardd
```

The reload command waits for the new daemon to become ready; if it times out, check the logs and run status/doctor. `systemctl reload` only sends the signal and does not provide the same wait guarantee. A restart leaves a protection gap and clears the PID registry: manually started agents must attach again, while the DSH heartbeat takes care of re-registering. If you also change control_socket, the command connects to the address in the new configuration; in that case use a service restart or send SIGHUP to the original instance. Group hot reload uses a double bank, but updating domain bindings and persisting them are subsequent phases, so it cannot be guaranteed that all domains switch at the same moment; judge any errors after the switch by checking the receipts together with the status output.

## 8. Observability

```bash
sudo censorguardctl audit                                      # Full event stream
sudo censorguardctl audit --domain dsh-web --result deny       # All denials in that domain, to verify actual interception
sudo censorguardctl audit --kind exec                          # Execution checks only; `--kind 2` is also accepted
sudo censorguardctl audit --kind file                          # File operations only; `--kind 1` is also accepted

sudo censorguardctl status          # Protection/auditing, base path, domains, policy sources, and root PIDs
sudo censorguardctl doctor          # Per-component health checks, with suggestions on failure
sudo censorguardctl status --json   # Full data and process trees, suitable for scripts
sudo censorguardctl doctor --verbose # Per-item check details
```

`status` uses the actual domain names as tree roots, with the base and each additional group as child nodes, and shows the policy source paths. A saved binding with no processes is marked `configured; no processes`, and unbound groups are listed under `Unbound policies`. The file source is the absolute path resolved at publish time, and the currently effective content is stored at the path shown by `Group snapshot`. stdin, API/Web sources, and unknown original sources of legacy policies are also labeled explicitly. **After editing a source file you must apply it again**; a restart restores the saved groups and bindings and does not re-read those group source files.

`apply`/`bind`/`remove`/`attach`/`unattach` show only the result, the policy/domain/PID, and the source or revision by default; when a script parses the legacy receipts, append `--json` to the corresponding command. For example: `sudo censorguardctl policy apply --policy web --file web.yaml --json`. In `status --json`, `bindings[]` lists the saved bindings, and `domains[].policies` lists the additional groups of running domains, where an empty array means base-only. `trees[].nodes[]` contains the PID, parent PID, root marker, and command, and a later `unattach --pid` uses the registered root PID. `doctor` returns the check result of each component and returns non-zero on failure. The business sockets and the managed gRPC are currently checked only for connection reachability, which is no substitute for real RPCs, controlled interception, or DSH Web integration testing.

Key event fields: every event carries a monotonic `sequence` (starting at 1), `daemon_boot_id` (to distinguish daemon restarts), and `dropped_before` (the cumulative number of drops for this subscriber). Events are not persisted; this is a real-time observation window.

A dynamically linked program may produce several `FILE ALLOW` events (reads by the dynamic loader, libc, locale, and configuration files). This represents file-open checkpoints, not that several executables ran; if you care only about execution events, filter with `--kind exec` or `--kind 2`.

An audited `DECISION` represents only the decision for that line's OP. The startup of cat/rm may be allowed while the subsequent read or delete of the file is denied, so `EXEC ALLOW` and `FILE DENY` for the same PID can appear together; this is consistent with the command reporting a permission error. `--kind 2` hides FILE DENY, so to check overall interception use `--domain dsh-web --result deny` without restricting exec. `--pid PID` observes all kinds of events for the same process but does not include its child processes; when several filters are given together they are intersected.

## 9. Testing

```bash
make check                                  # Formatting, Clippy, and script and tool syntax
make test                                   # Rust unit and policy tests
make build
make bpf
cd plugins/dsh-censorguard && pnpm build     # DSH plugin build
# Return to the repository root; real-machine tests require root + BPF LSM
sudo make integration-policy-entry
sudo make integration
```

Plugin tests use `make plugin-test`; you can also run `node plugins/dsh-censorguard/test/audit.test.mjs`, `node plugins/dsh-censorguard/test/host.test.mjs`, and `node plugins/dsh-censorguard/test/bootstrap.test.mjs` separately to verify the 11 actual subtests. A complete compile, the full integration run, and DSH Web integration testing must be performed together.

A continuous interaction test can run several commands inside one controlled bash:

```bash
sudo censorguardctl spawn --domain dsh-web -- bash
# In the new bash, try to read a protected file, run a restricted command, and connect to a restricted address
# exit leaves this controlled shell
```

The target inherits sudo's root identity by default; to test as an ordinary user, use `spawn --domain dsh-web -- runuser -u USER -- bash` instead. The administration terminal and the daemon should stay outside the controlled tree. When the target exits, only the root registration is released by default, and surviving descendants remain controlled; `--keep` keeps the root registration. Only running `unattach` on a still-running root releases it and its descendants from management:

```bash
sudo censorguardctl status
sudo censorguardctl unattach --pid ROOT_PID
```

Other roots independently registered in the same domain and their subtrees are preserved. The PID must be a registered root; process tree scans and concurrent forks do not constitute a fully synchronized transaction.

## 10. Troubleshooting

| Symptom | Cause and Resolution |
|---|---|
| `socket parent must be owned by uid 0 ...` | The parent directory of the socket has unsuitable permissions (such as /tmp with 1777). Create a dedicated directory: `sudo install -d -m 0755 /run/agsec` |
| Startup reports `unknown field 'enable_file'` and similar | Move the switches into the daemon section as described in §3 and remove the shared groups/domains; for private legacy snapshots, back them up and check the version before migrating |
| The daemon restarts repeatedly | Check the `daemon` configuration in `/etc/censorguard/base.yaml` and the binary version |
| `Text file busy` when copying the binary | The binary is running; run `systemctl stop` first and then copy |
| ctl reports `No such file or directory` | The daemon is not started or the socket paths differ; first confirm `[READY]` in the log |
| `policy apply`/`bind`/`remove` reports a permission error | root is required (SO_PEERCRED); use sudo |
| Rules do not match | file/exec rules are compiled by inode, so after the target file is recreated you must re-apply the group or restart for the baseline (§3.2); use status to confirm the policy and domain bindings |
| No ALLOW events are visible | Only DENY is recorded by default; configure `daemon.audit_<dimension>: true` and restart, or add `+audit` to the rule |
| DSH attach reports `references uninstalled group` | The DSH policy group has not been pushed; have root run `sudo censorguardctl policy apply --policy censorguard-dsh-default --file config/policy.dsh-default.yaml` |
