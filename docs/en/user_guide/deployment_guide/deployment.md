# Installing and Using CensorPivot from Scratch

This document describes how to install and run the full AgentCensor stack from source on a single Linux host. CensorPivot is not a replacement for CensorFS, CensorGuard, or CensorScope; it requires the binaries, configuration, and daemons of all three components.

`cargo build` and `cargo test` only build and test the files of the current project. They do not create system users, and they do not install the components into `/usr`. If you run the old per-directory manual install commands in the README directly, you will see:

```text
install: invalid user 'censorpivot'
sudo: unknown user censorpivot
```

The direct cause is that the `censorpivot` system user has not been created yet; it does not mean the tests failed. The unified installer described below creates it.

## 1. Prerequisites

The supported full runtime environment is Linux with systemd, cgroup v2, FUSE, BTF, and a kernel with BPF LSM enabled. The following build tools are required:

- Rust/Cargo; CensorScope currently requires Rust 1.90+;
- `make`, clang 17+, `llvm-strip`, `bpftool`, and the libbpf headers;
- `sudo`, `systemd`, `useradd`, and `groupadd`;
- The CensorFS persistent directory should reside on a local ext4 or XFS file system, not on NFS, OverlayFS, or tmpfs.

Run the diagnostics from the repository root. Before the first installation they report missing components, which is expected, and they show the repair commands:

```bash
cd /root/AgentCensor
sudo CensorPivot/scripts/install-agentcensor.sh doctor
```

The diagnostics must report `cgroup v2` as healthy before you can run `start`. The first line of the following commands should output `cgroup2fs`, and the second line should list the controllers:

```bash
stat -fc %T /sys/fs/cgroup
cat /sys/fs/cgroup/cgroup.controllers
```

If the current system still uses cgroup v1, run the following on openEuler/RHEL systems that use GRUB and `grubby`:

```bash
sudo grubby --update-kernel=ALL \
  --args="systemd.unified_cgroup_hierarchy=1 cgroup_no_v1=all"
sudo reboot
```

After rebooting, run the verification commands above and `doctor` again. Do not mount over `/sys/fs/cgroup` directly on a running cgroup v1 system; doing so breaks the services that systemd already manages. If you run inside a container, the host must also provide a writable cgroup v2 hierarchy to the container; otherwise run AgentCensor in a virtual machine or on the host instead.

## 2. Install the Three Components in Order

By default the installer performs a release build from the adjacent `CensorFs/`, `CensorGuard/`, and `CensorScope/` source directories, and then installs the binaries to fixed paths. A failure at any step preserves the original build output and suggests the next step.

```bash
cd /root/AgentCensor
sudo CensorPivot/scripts/install-agentcensor.sh fs
sudo CensorPivot/scripts/install-agentcensor.sh guard
sudo CensorPivot/scripts/install-agentcensor.sh scope
```

The three commands complete the following:

| Command | Main Installation Result |
|---|---|
| `fs` | `/usr/local/bin/censorfs`, `/usr/libexec/censorfs/*`, and the storage and runtime directories |
| `guard` | `/usr/sbin/censorguardd`, `/usr/bin/censorguard*`, the BPF objects, and the AgentCensor policies |
| `scope` | `/usr/sbin/censorscoped`, `/usr/bin/censorscopectl`, and the operator configuration |

If CensorGuard reports during installation that BPF LSM is not enabled, the installation files are still installed, but the daemon cannot run properly. Add `bpf` to the kernel `lsm=` boot parameter and reboot until the output of the following command contains `bpf`:

```bash
cat /sys/kernel/security/lsm
```

## 3. Install Pivot and the Unified Service

After all three components succeed, run:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh pivot
```

This command:

- creates the system group and the non-root system user `censorpivot`;
- installs `/usr/local/bin/censord` and `/usr/local/bin/censorpivot`;
- installs `/etc/agentcensor/censord.json` and `/etc/censorpivot/config.json`;
- installs sudoers rules that permit only invocation of the CensorFS mounter;
- installs `agentcensord.service` and `censorpivot.service`.

You can also complete sections 2 and 3 with a single command:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh all
```

By default the installer preserves existing configuration. To confirm that you want to replace it with the current examples from the repository, use:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh --force-config pivot
```

Configuration overwritten this way is saved as a `.bak` file in the same directory.

## 4. First-Time Initialization and Startup

The first startup imports the current contents of `/var/lib/agentcensor/workspace` as the initial baseline of the CensorFS `main` branch. If you want to use an existing project, place it in that directory before the first `start`. Once the CensorFS superblock has been created, repeated startups do not re-import or overwrite the baseline.

```bash
sudo CensorPivot/scripts/install-agentcensor.sh start
```

`start` checks cgroup v2 first; if the prerequisites are not met, it neither enables nor starts any AgentCensor service. If a systemd startup fails, the installer automatically prints the full service status and the most recent 100 log lines, so you do not have to guess which component failed first.

`start` executes the following sequence:

1. Stop the two existing unified services and wait for the three components they manage to exit;
2. Refuse to conflict with a running `censorfsd.service`, `censorguardd.service`, or standalone CensorScope;
3. Start `agentcensord.service`;
4. Run `censord init` to initialize the three components idempotently;
5. Run `censord run` to supervise the three daemons uniformly in the foreground and wait for the three control planes to become healthy;
6. Push the `censorguard-dsh-default` policy group idempotently;
7. Start `censorpivot.service` under its dedicated user;
8. Run two doctor checks.

In unified mode, do not enable the component services separately. They contend with `censord` for Unix sockets and state locks.

## 5. Status Checks and Shutdown

To check status:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh status
sudo CensorPivot/scripts/install-agentcensor.sh doctor
```

To check both layers:

```bash
sudo /usr/local/bin/censord doctor --config /etc/agentcensor/censord.json
sudo -u censorpivot /usr/local/bin/censorpivot doctor
```

To view the logs:

```bash
sudo journalctl -u agentcensord.service -n 100 --no-pager
sudo journalctl -u censorpivot.service -n 100 --no-pager
```

To stop all processes:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh stop
```

systemd stops Pivot first and then sends `SIGTERM` to the unified supervisor. `censord` terminates the three independent process groups, waits for them to be reaped, and sends `SIGKILL` after the timeout so that no components are left behind.

## 6. Install the DSH Composite Plugin

Once the native daemons are healthy, install the CensorPivot DeepSeek Harness (DSH) composite plugin, which bundles FS, Guard, and Scope. It requires Node.js 22+, pnpm, and DSH `0.1.5-rc.2`:

```bash
CensorPivot/scripts/install-dsh-censorpivot.sh
```

This step only configures the DSH `web` and `headless` profiles and does not install the native daemons, so it must come after the native component installation described above. If you use the `/root/deepseek-harness` source and have no global `dsh` command, run it directly (no spaces are allowed around `=`):

```bash
DSH_ROOT=/root/deepseek-harness \
  CensorPivot/scripts/install-dsh-censorpivot.sh
```

You can also set `DSH_BIN=/absolute/path/to/dsh` to point to the real executable. The newer installer also detects the current DeepSeek Harness source directory automatically, as well as the `/root/deepseek-harness` adjacent to AgentCensor. Plugin dependencies use the standard pnpm store; if that directory is not writable, set a variable such as `DSH_PNPM_STORE_DIR=/root/.dsh/pnpm-store` and retry.

By default every installation regenerates the composite package from the current source of the three components, so that an old `dist/` cannot mask a fix. The installer reuses a prebuilt package only when `CENSORPIVOT_PACKAGE_DIR` is set explicitly or a package directory argument is passed.

The incorrect form `DSH_BIN = /root/deepseek-harness/` is interpreted by Bash as running a command named `DSH_BIN`. In addition, the source directory should be configured as `DSH_ROOT`; `DSH_BIN` is only for a real executable or command name.

After installation, start the web entry point from the source root:

```bash
cd /root/deepseek-harness
pnpm dsh web
```

The composite plugin detects the current source root and starts each headless worker through the same `pnpm dsh` entry point, so no separately installed global `dsh` is required.

If you update the Guard or Scope plugin in this repository, run the composite plugin installation command again and restart `dsh web`. Running only `cargo build` does not refresh the npm packages already installed in the web profile. You can verify with `pnpm dsh plugin --profile web list --depth 0`: Guard must be at least `0.5.1`, and the Scope session proxy at least `0.1.4`. For a source build of DSH, the web entry point and the headless workers should be started from the same `DSH_ROOT`; if the working directory from which you start the web entry point is not the DSH source root, also set `DSH_ROOT=/absolute/path/to/deepseek-harness`.

## 7. Common Errors

### `invalid user 'censorpivot'`

The Pivot system installation has not been performed yet. Run:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh pivot
```

### `CensorFS/CensorGuard/CensorScope is not installed`

Run the `fs`, `guard`, or `scope` subcommand indicated by the error. `pivot` checks the three components before building, so it does not leave a half-installed Pivot configuration behind.

### `BPF LSM is not enabled` or Guard Fails to Start

Confirm that `/sys/kernel/btf/vmlinux` exists and that `/sys/kernel/security/lsm` contains `bpf`. Fix the kernel boot parameters, reboot, and then run `start`. Installing clang/bpftool alone is not a substitute for runtime BPF LSM.

### `/dev/fuse` Is Missing

```bash
sudo modprobe fuse
ls -l /dev/fuse
```

### `cgroup v2 is unavailable at /sys/fs/cgroup`

This does not indicate a missing component; the current kernel boot configuration still does not provide a unified cgroup v2. Enable it as described in section 1 and reboot; after confirming that `/sys/fs/cgroup/cgroup.controllers` exists, reinstall the latest systemd units and start:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh pivot
sudo CensorPivot/scripts/install-agentcensor.sh doctor
sudo CensorPivot/scripts/install-agentcensor.sh start
```

### `standalone service ... is already running`

The unified supervisor and the standalone component services cannot run at the same time. For example:

```bash
sudo systemctl disable --now censorfsd.service censorguardd.service
sudo /usr/sbin/censorscoped stop
sudo CensorPivot/scripts/install-agentcensor.sh start
```

### `socket parent must be owned by uid 0 and not writable by group/other`

CensorGuard refuses to create the security control socket in a directory that is writable by the group or by other users. Reinstall the units with the latest installer; it corrects `/run/censorguard` to be owned by root with mode `0750`:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh pivot
sudo CensorPivot/scripts/install-agentcensor.sh start
```

### Configuration Still Points to the Old `/usr/local/bin` Paths

Existing configuration is preserved. Compare it with `.example.json` first, confirm that there are no customizations worth keeping, and then run:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh --force-config pivot
```

### `cargo test` Reports Two Guard Launcher Tests as Ignored

This is the expected result. Those two tests explicitly require a real `censorguard-exec` to be installed, and ordinary unit tests do not run them automatically; `test result: ok` indicates that the tests succeeded. After a complete host installation you can run the ignored tests individually as their messages suggest.
