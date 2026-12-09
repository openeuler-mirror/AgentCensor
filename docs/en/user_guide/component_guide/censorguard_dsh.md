# DSH Plugin Guide

This document describes the architecture, installation, usage, and troubleshooting of the CensorGuard DSH plugin. The plugin provides **whole-tree wrapping** security protection for DeepSeek Harness (DSH): when the DSH main process starts, it automatically attaches to the daemon, and from then on the entire process tree (including child processes that are not started through any plugin channel) is under eBPF LSM enforcement.

For the system build, see the [Build Guide](../../../../CensorGuard/docs/构建指南.md); for general CensorGuard usage, see the [User Manual](../../../../CensorGuard/docs/使用手册.md).

## 1. Architecture Overview

### 1.1 Whole-Tree Wrapping (Degrades Without Blocking by Default)

When the DSH main process starts, the first Bootstrap plugin to activate calls `attach_self` through `dsh.sock` (the PID is taken from SO_PEERCRED and cannot be forged), the daemon registers that process as the tracking root, and from then on the entire process tree (automatic inheritance through fork plus a pending degradation layer) is under enforcement.

If attach does not succeed (the daemon is not running / the policy group has not been pushed / the hook is not mounted, and so on), Bootstrap switches to the **degraded** state and still provides `censorguardReady`: **DSH starts as usual**, the WebUI shows **Protection Not Enabled**, and the background retries with exponential backoff, switching to protected automatically once the daemon is ready, with no DSH restart required. If you need the strict semantics of "do not start without protection", change `blockOnFailure` in `cordis.patch.yml` to `true` (fail-closed: a failed attach makes the DSH startup fail).

### 1.2 Three Channels

```text
Self-service channel: DSH Bootstrap → dsh.sock (0666) attach_self / status_self / tree_self
        5s heartbeat comparing boot_id; a daemon restart triggers an automatic re-attach

Delegated channel: DSH Host plugin → censorguard-grpc (127.0.0.1:50051, unprivileged)
        → ui.sock (0666) read/write of allowlisted group policies + runtime switch toggling
        (the daemon never listens on the network; under systemd, daemon --spawn-grpc forks the daemon automatically)

Event channel: eBPF ringbuf → daemon events.sock → gRPC stream
        → Host bounded cache (5000 entries / 10 MiB) → Client long polling → WebUI audit tab
```

Events carry a monotonic `sequence` (starting at 1), `daemon_boot_id` (to distinguish daemon restarts), and `dropped_before` (the cumulative number of drops). A disconnected line, a daemon restart, and a full ringbuf all leave gap marker entries in the audit list, so no illusion of "complete logs" is created.

### 1.3 Plugin Package Structure

`plugins/dsh-censorguard/` is itself a single package, `@censorguard/dsh` (no workspace):

| Module | Responsibility |
|---|---|
| `src/runtime` | attach client, heartbeat watchdog, and protection state machine (internal module, reused by bootstrap/host) |
| `src/bootstrap` | Cordis entry point (`@censorguard/dsh/bootstrap` subpath); activates first and provides the `censorguardReady` service after attach |
| `src/host` | gRPC bridge (`@censorguard/dsh/host` subpath): mounts the two RPC prefix routes `/censorguard-read` (readable once the trust fence lets the request through) and `/censorguard-admin` (loopback only) on the webServer; bounded cache for audit event streams |
| `src/ui` + `src/client` | Browser half (bare package name `@censorguard/dsh` entry + `./client` export): security policy settings page plus the Security Interception Audit tab |
| `cordis.patch.yml` | Plugin rows and dependency gates (`dsh.bundle` declaration; the plugin enters the layer list automatically after `dsh plugin add`) |

> Why the UI entry uses the bare package name while bootstrap/host use subpaths: client-modules runs `require.resolve('<name>/package.json')` on the entry name to find the `dsh.client` declaration, and a subpath entry cannot resolve to package.json and is therefore treated as a non-client row.

## 2. Prerequisites

| Condition | How to Verify |
|---|---|
| The daemon is running with `--spawn-grpc` | `systemctl status censorguardd`; `ss -tln \| grep 50051` |
| The gRPC adapter is installed | `ls /usr/bin/censorguard-grpc` |
| The DSH policy group has been pushed by root | `sudo censorguardctl policy-dump \| grep censorguard` |
| The current user is in the `censorguard` group | `id \| grep censorguard` (**you must log in again after joining the group for this to take effect**) |
| DSH is available and the profile is initialized | Any of the four: `--dsh` pointing to the source repository, `$DSH_BIN`, `dsh` on PATH, or `@deepseek-ai/dsh` reachable through npx; `ls ~/.dsh/profiles/web/` |
| The plugin has been built | `plugins/dsh-censorguard/dist/` and `lib/client.js` exist |

## 3. Installation Steps

### 3.1 Build the Plugin

```bash
cd plugins/dsh-censorguard
pnpm install && pnpm build
```

### 3.2 One-Time Root Preparation

```bash
# Push the DSH default policy group (blocklist-style, so that DSH can still start; persistent across restarts, needed only once)
sudo censorguardctl policy apply \
    --name censorguard-dsh-default \
    --file config/policy.dsh-default.yaml

# Add ordinary users who use DSH to the censorguard group (only group members can connect to the sockets)
sudo usermod -aG censorguard <username>
```

> After a user is added to the group, that user **must log in again** (or restart the session); otherwise the SO_PEERCRED check finds that the user lacks execute permission on the socket and attach reports `EACCES`.

### 3.3 Install into the DSH Profile

Run the following as an ordinary user (using a source repository to invoke dsh as an example):

```bash
cd ~/deepseek-harness-master
pnpm dsh plugin --profile web add /path/to/CensorGuard/plugins/dsh-censorguard
```

The plugin is a **single package**: its `dsh.bundle` declaration makes it enter the profile layer list automatically after `dsh plugin add`, and `cordis.patch.yml` is layered into the composition tree along with it. When the plugin is installed into the **profile data directory** (`$DSH_HOME/profiles/<name>`, default `~/.dsh`), the dependency there is a symbolic link pointing back to the plugin workspace; the source repository is only used to invoke the CLI and is not modified.

To verify the assembled result (offline composition of the patch layer, without starting any service):

```bash
pnpm dsh --profile web --dump-config     # The output should contain the three lines censorguard-bootstrap/host/ui
# Or the verification script shipped with the plugin (a four-level probe chain locates dsh: --dsh / $DSH_BIN / PATH / npx fallback)
node /path/to/plugins/dsh-censorguard/bin/dump-config.mjs --dsh ~/deepseek-harness-master
```

> To migrate from the old four-package layout: `pnpm dsh plugin --profile web remove @censorguard/dsh-bundle
> @censorguard/dsh-bootstrap @censorguard/dsh-host @censorguard/dsh-client`,
> then add the single package as described above.

### 3.4 Verification

```bash
pnpm dsh web        # Start DSH; the log should show:
                    # [censorguard-bootstrap] attach succeeded: domain=dsh-<uid>-<tgid>-<start> ...
                    # [censorguard-host] RPC channel registered: ...

# Or the standalone self-check script (does not start DSH)
node scripts/test/censorguard-dsh-selfcheck.mjs
```

After a successful attach, the domain name has the form `dsh-<uid>-<tgid>-<starttime>` (for multiple DSH instances you can give bootstrap an `instanceHint` in the bundle's `cordis.patch.yml` to distinguish them).

## 4. Usage

### 4.1 WebUI: Security Policy Settings Page

A **Security Policy** block appears in the settings area of the DSH WebUI:

- **Status bar**: protection state (protected/degraded), domain name, policy version, daemon boot ID, and hook health.
- **Policy editor**: shows and edits the YAML source of the currently bound group directly; **Validate Policy** only compiles without taking effect; **Save and Reload** uses optimistic locking on the version (if someone else has modified the policy, it prompts you about the conflict and re-reads). You can edit only the currently bound group, and cannot touch `__base__` or other groups.
- **Runtime switches**: the six enable/audit switches take effect as soon as they are clicked (equivalent to `ctl set`).

Permission boundary: **only a browser on the local host (loopback) can call the write interface**; a remote browser that opens the WebUI is read-only, and write requests are rejected at the RPC channel layer (403).

### 4.2 WebUI: Security Interception Audit Tab

The third tab of the session view, **Security Interception Audit** (after the conversation and trace tabs):

- Intercepted and audited events (FILE/EXEC/NET/GUARD) scroll in real time; you can filter by type and by allow/deny, and click an entry to see its full details (pid/comm/target/arguments/rule version).
- The status bar at the top shows the stream state (live/reconnecting), the number of dropped events, the number of cache evictions, and the daemon boot ID.
- Gaps are shown honestly: drops on the daemon side (`dropped_before`), drops while disconnected (a sequence jump), and daemon restarts all appear in the list as gap marker entries.

### 4.3 Domain Lifecycle

- A successful attach brings the whole tree under management; the daemon reclaims the domain automatically when the root process exits, so no cleanup is needed when DSH stops.
- Bootstrap validates the daemon boot ID with a heartbeat every 5 seconds: it re-attaches automatically after a daemon restart, and when the daemon is unreachable it switches to the degraded state and retries with exponential backoff, during which the WebUI shows that protection is not enabled (non-blocking by default; with `blockOnFailure: true` the gate entry points do not become Ready).
- A DSH plugin update (HMR/dispose) only disconnects the connection and does not release the tree from management.

## 5. Uninstallation and Updates

### 5.1 Uninstallation

```bash
pnpm dsh plugin --profile web remove @censorguard/dsh
```

The patch layer is removed along with the package, all inject gates fall back to the original DSH configuration, and DSH starts again without protection.

### 5.2 Update the Plugin Code

The `@censorguard/dsh` dependency in the profile is a **symbolic link to the plugin workspace**, so updating only requires rebuilding the workspace artifacts and restarting DSH:

```bash
cd plugins/dsh-censorguard && pnpm build
# Restart DSH (pnpm dsh web)
```

### 5.3 Upgrade the Daemon / gRPC Adapter

```bash
sudo systemctl stop censorguardd
sudo cp target/release/censorguardd /usr/sbin/ && sudo cp target/release/censorguard-grpc /usr/bin/
sudo systemctl start censorguardd
# DSH re-attaches automatically once the heartbeat detects a boot_id change; no DSH restart required
```

## 6. FAQs

| Symptom | Cause and Resolution |
|---|---|
| The WebUI protection status shows **Protection Not Enabled** and the log contains `references uninstalled group "censorguard-dsh-default"` | The policy group has not been pushed: have root run `policy apply` from §3.2. After it is pushed, the plugin's background retry switches to protected automatically, with no DSH restart required |
| The WebUI protection status shows **Protection Not Enabled** and the log contains `connect EACCES /run/censorguard/dsh.sock` | The user is not in the `censorguard` group, or has not logged in again after being added to it |
| The DSH startup fails outright with an attach-related error | `blockOnFailure` in `cordis.patch.yml` has been changed to `true` (fail-closed); restore the default `false` to start in the degraded state |
| The WebUI cannot connect and reports `ECONNREFUSED 127.0.0.1:50051` | The gRPC adapter is not running: the systemd unit must carry `--spawn-grpc --grpc-bin /usr/bin/censorguard-grpc` (`daemon-reload` + restart after reinstalling); for a manual deployment, run `sudo censorguard-grpc` |
| The WebUI reports `Cannot find module .../lib/client.js` | The client browser bundle has not been built: `cd plugins/dsh-censorguard && pnpm build` |
| `pnpm install` in the plugin directory reports `ERR_PNPM_IGNORED_BUILDS` | pnpm ≥10 blocks the build scripts of esbuild/protobufjs: the plugin root's `pnpm-workspace.yaml` already allowlists them, so confirm that it exists and has not been deleted |
| Saving a policy reports `requires policy_yaml and expected_revision` | An old deployment issue caused by a mismatch between the daemon and unit versions (already fixed); upgrade to a build after 59d54d0 and keep the binaries in sync |
| Saving a policy shows **Version Conflict** | Someone else or another client has already modified the policy; click **Reload** to get the latest version and edit again |
| Many gap entries in the audit tab | Distinguish them by message: drops reported by the daemon (full ringbuf / slow consumer), reconnection after a disconnect, and daemon restarts are all recorded normally; continuous drops indicate that the event volume exceeds the consumption capacity |
| DSH process memory keeps growing | An old-version bug in the audit stream reconnection (fixed in 59d54d0); upgrade the plugin and restart DSH |
| attach succeeds but child processes are not intercepted | Was the process already present before attach and not seeded? Restart it with `spawn` or confirm that `seed: true` is set (enabled by default) |
