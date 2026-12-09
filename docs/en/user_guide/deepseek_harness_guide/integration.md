# CensorFS × DeepSeek Harness — Parallel Worlds (FUSE-Isolated Coupling Edition)

This directory is the DeepSeek Harness integration bundle shipped with CensorFS. It provides two coexisting paths: the default `branch_explore` uses `censorfs-mounter` to place each Variant's complete Harness child process into an independent CensorFS mount namespace; `branch_explore_inprocess` keeps the agent/model context in the Web Host and delegates only file and shell execution to a dedicated Namespace Runner. Both paths use the real `/workspace`, while Harness sessions, model credentials, logs, and caches stay outside the workspace.

**Shared FUSE data plane**: each variant gets an independent CensorFS View (a copy-on-write overlay) that writes to a private Upper/Delta; only `prepare`→Candidate→`publish` merges the delta into a new Generation. There is no shared file system mode and no git worktree mode.

Currently adapted to DeepSeek Harness `0.1.5-rc.2` (npm packages `@deepseek-ai/*@0.1.5-rc.2`, git tag `dsh-v0.1.5-rc.2`). Harness is still a developer preview; before upgrading you must re-run the unit tests here, the Session event snapshot, and the openEuler real-machine smoke tests.

## Architecture: Three Collaborating Parts

This integration consists of three collaborating parts, coupled at runtime through a Unix socket protocol (it is not packaged as a single bundle):

```
Web profile (parent process, control plane)
  └─ censorfs-parallel-worlds plugin (src/ + client/ in this directory)
       ├─ FuseProvider (src/fuse-provider.js)
       │     ├─ Creates a Unix socket server; argv passes through --event-socket <path>
       │     ├─ spawns child process → censorfs-mounter → bin/dsh-jsonrpc-agent
       │     └─ Writes control JSON lines to the socket (cancel / update-policy)
       │
       └─ Headless profile (child process, one per variant)
             ├─ bin/dsh-jsonrpc-agent —— one-shot sh adapter shell (see below)
             │     ├─ Rebuilds the environment wiped by sudo env_reset
             │     ├─ Parses --model/--provider and generates a --patch overriding agent-default-model
             │     └─ exports DSH_EVENT_SOCKET, then execs dsh --profile headless
             │
             └─ event-exporter plugin (event-exporter/ in this directory)
                   ├─ ctx.on('session/event') → writes JSON lines to the socket (event stream out)
                   └─ sock.on('data') → agent.cancel() / agent.steer() (control stream in)
```

**Key point**: the logic for bidirectional control (cancel / update-policy) lives in `event-exporter` (which calls the DeepSeek Harness (DSH) `agent.cancel`/`agent.steer`), **not in `dsh-jsonrpc-agent`**.

### What `bin/dsh-jsonrpc-agent` Is

It is **not** the "complete JSON-RPC session protocol binary" assumed by the original design — DeepSeek Harness has never released such a binary. It is a **phase-1 one-shot POSIX sh adapter shell** that does three concrete things:

1. **sudo env_reset remediation**: the mounter runs through `sudo -n`, and `env_reset`+`secure_path`+`always_set_home` wipe the entire environment that FuseProvider constructed (no node on PATH, HOME turned into /root). The shell rebuilds `HOME/DSH_HOME/PATH`; otherwise the child process cannot even find `dsh`.
2. **Model pass-through**: argv can pass through sudo (env cannot), so the shell parses `--model/--provider` and generates a `--patch` YAML that overrides the headless `agent-default-model`.
3. **Event socket bridging**: it turns `--event-socket` into `DSH_EVENT_SOCKET` for event-exporter to use.

Scope: the task is passed in through `--task-file` (a shared file referenced by argv), and the result is returned through `--result-file`; stdio is only a fallback. The reason is that the host Harness takes protocol-level control of the stdio of processes spawned by plugins (relaying through a socketpair, without forwarding raw stdin/stdout bytes), whereas a file channel is reliable in both environments. Events and control still go through the event socket. It has no session.run/event/cancel protocol of its own — the phase 2 bidirectional control goes through the reverse channel of the event-exporter socket.

## Closed Loop Already Landed

- `/explore [2-4] [--mode fuse|inprocess] <task>`: lets the Coordinator generate genuinely different strategies and call the exploration tool; when `--mode` is omitted it uses `branch_explore` (the FUSE track).
- `branch_explore`: creates 2–4 Variants from the same `(Generation, head_seq)`, with complete child Harnesses modifying real files in parallel.
- After a worker succeeds, `Prepare` turns it into an immutable Candidate; failures, cancellations, and timeouts `Abort` automatically.
- Candidate validation runs in a newly created read-only View; each validation uses an independent View, and the build and temporary directories point to `tmpRoot/<run>/<variant>`. Validation results are tri-state: `passed` / `failed` / `unvalidated` (validation is skipped when no validation profile is configured).
- Persisted Session events rebuild the arena; refreshing the page does not depend on in-memory worker objects.
- Web cards: a Git Graph branch diagram plus a tabbed Variant detail view (activity / system-level / validation / file changes / agent summary), a comparison table, and a global subagent graph (a vertical tree-style swimlane with a time flow).
- The **Preview**, **Adopt**, and **Discard** buttons call the existing `commands` Host Remote and produce no model calls. Before adoption, the server rebuilds the Run from the current Session events and then verifies the Candidate against the original Head.
- When publishing encounters a Head change, it records `variant-stale`, keeps the Candidate, and does not overwrite the new Head.
- Static site preview uses a temporary read-only Candidate mount, binds only `127.0.0.1`, and closes automatically after ten minutes by default.
- **Bidirectional control**: `/censorfs-abort` sends `cancel` over the socket and the child process's agent cancels gracefully (falling back to SIGTERM if it does not exit within 3 seconds); `/censorfs-policy` sends `update-policy` over the socket, the child process injects the policy directive through `agent.steer`, and re-directs while running without a restart.

The ranking rule is an explainable MVP Judge: the `passed` and `unvalidated` tiers are ranked from high to low, and only plans that explicitly `failed` or that do not pass `requiredPassed` are eliminated; within the same tier, plans are further sorted by the number of failed checks, the number of changed paths, and elapsed time. The main agent should still interpret the relative merits in light of the task semantics; ranking does not publish automatically.

## Installation (Currently the Only Path: From the Source Repository)

The plugin has not yet been published to the npm registry — **the only supported installation method is a tarball installation packaged from the source repository**. The target machine must be openEuler/Linux with `/dev/fuse`, mount namespaces, and an XFS/ext4 backing store.

```bash
# 0) Get the source (the installation machine and the build machine can be the same)
git clone https://atomgit.com/cloudyyy1234/BranchorFS
cd CensorFS

# 1) CensorFS binaries (censorfs / censorfsd / censorfs-mounter)
#    With a release archive: CENSORFS_RELEASE_URL=… ./scripts/install-censorfs-binaries.sh
#    Without an archive, build locally: source ~/.cargo/env && cargo build --release --locked
#                        then install to $PATH yourself or point CENSORFS_COMMAND/MOUNTER at target/release

# 2) Package the two plugin tarballs (main plugin + event-exporter)
./scripts/package-explore.sh ./dist/explore

# 3) Deploy on the target machine (install the adapter, install into the web/headless profiles, write the environment file)
#    You must supply the credentials file yourself: /secure/.credentials.yaml (the official dsh credentials layer, the only reliable key source for child processes after sudo env_reset)
DSH_CREDENTIALS_FILE=/secure/.credentials.yaml ./scripts/deploy-explore.sh ./dist/explore
source ./censorfs-explore.env

# 4) Data plane
./integrations/deepseek-harness/demos/run-demo.sh code-fix /some/xfs-or-ext4/dir   # init store + daemon + demo
```

> Direct installation from the Registry (such as `dsh plugin --profile web add @censorfs/deepseek-harness`) becomes available only **after** the plugin is published to npm/gitcode packages; do not use that form before publication.

## Packaging and Deployment

The repository root provides repeatable two-plugin packaging and target-machine deployment entry points. Packaging produces two tarballs, the main plugin and `event-exporter`, and generates a SHA-256 file for each package; a tarball installation does not trigger the `link:` peer dependency trap of a local directory installation:

```bash
# Run on a Linux/openEuler build machine
scripts/package-explore.sh ./dist/explore

# Run on the target machine; the second argument can be omitted, defaulting to dist/explore in the repository
DSH_CREDENTIALS_FILE=/secure/path/.credentials.yaml \\
  scripts/deploy-explore.sh ./dist/explore
source ./censorfs-explore.env
```

`deploy-explore.sh` installs `dsh-jsonrpc-agent`, installs the main plugin into the `web` profile, installs `event-exporter` into the `headless` profile, and writes a minimal environment file. It does **not** write `DEEPSEEK_API_KEY` into any file; because child processes may go through sudo `env_reset`, you must provide the official DSH `.credentials.yaml` through `DSH_CREDENTIALS_FILE`, and deployment fails outright when it is missing. The three CensorFS Rust binaries are still installed separately by `scripts/install-censorfs-binaries.sh`.

After packaging and deployment are complete, first run the model-free command and file checks, then run a real `branch_explore` as described in the "Validation" section; a real explore incurs model costs.

### Upgrading from an Old Installation (Directory `file:` Era → Tarball)

Early versions installed from a directory with `file:`, and the profile may still contain a **stale physical copy** (source changes have no effect, and it may even be missing new files). Upgrade steps:

```bash
export DSH_HOME=$HOME/.dsh
dsh plugin --profile <web|headless> remove @censorfs/deepseek-harness
rm -rf "$DSH_HOME/profiles/<profile>/node_modules/@censorfs/deepseek-harness"   # Critical: remove the stale copy
dsh plugin --profile <profile> add /path/to/censorfs-deepseek-harness-0.1.1.tgz
# Verify that the new code is what loaded (it should contain fuse-provider.js and the file channel marker):
grep -c 'task-file\|taskFilePath' "$DSH_HOME/profiles/<profile>/node_modules/@censorfs/deepseek-harness/src/fuse-provider.js"   # Expect ≥ 1
```

A tarball with the same version number is reused by the pnpm store, which makes it look as if it was installed but not replaced, so always `remove` and delete the copy before adding.

### Pre-Release Self-Test Checklist

Before committing a change, self-test locally and on the target machine according to the following table (all are free of charge except the last row):

| # | Check | Command | Expected |
|---|---|---|---|
| 1 | Plugin unit tests | `cd integrations/deepseek-harness && node --test --test-isolation=none` | All green (Windows); on Linux you can drop `--test-isolation` |
| 2 | Adapter syntax | `sh -n integrations/deepseek-harness/bin/dsh-jsonrpc-agent` | No output |
| 3 | Rust build | `cargo build --release --locked` | Success |
| 4 | Rust tests | `TMPDIR=/var/tmp cargo test --locked` (the backing store must be XFS/ext4; a tmpfs /tmp is rejected) | All green (core_flow 20/20) |
| 5 | Packaging | `scripts/package-explore.sh` | Two tarballs + `.sha256` |
| 6 | Deployment smoke test | `DSH_CREDENTIALS_FILE=… scripts/deploy-explore.sh` | The web/headless entry probes report `ENTRY_IMPORT_OK` |
| 7 | Adapter smoke test | `echo 'reply: OK' \| $DSH_CENSORFS_CHILD_COMMAND --model … --provider …` | Outputs `OK`, exit 0 |
| 8 | Real-machine explore (optional, costs money) | See the "Validation" section | Ranking returned, candidates queryable, publish goes through CAS |

### The Peer Dependency Trap When Installing from a Local Directory

By default, `dsh plugin`/pnpm produces a `link:` symbolic link when installing a local plugin from a directory, and if peer packages cannot be resolved at runtime it reports `Cannot find package '@deepseek-ai/dsh-llm'`. Prefer the `pnpm pack` + tarball flow described above; if you must install from a directory, switch to a `file:` copy installation and add the peers:

```bash
pnpm add file:/path/to/CensorFS/integrations/deepseek-harness
pnpm add @deepseek-ai/dsh-sdk-client@0.1.5-rc.2 @deepseek-ai/dsh-sdk-protocol@0.1.5-rc.2
```

After installation, confirm resolvability with an entry probe: `node -e "import(process.env.HOME + '/.dsh/profiles/<profile>/node_modules/@censorfs/deepseek-harness/src/index.js').then(() => console.log('ENTRY_IMPORT_OK'))"`.

### Runtime Environment Variables (Reference)

`deploy-explore.sh` writes a `censorfs-explore.env` file (just `source` it); the equivalent minimal set for a manual deployment is:

```bash
export CENSORFS_SOCKET=/run/censorfs/control.sock     # CensorFS daemon socket
export CENSORFS_COMMAND=/usr/local/bin/censorfs
export CENSORFS_MOUNTER=/usr/local/bin/censorfs-mounter
export DSH_CENSORFS_CHILD_COMMAND=/usr/local/bin/dsh-jsonrpc-agent
```

`bin/dsh-jsonrpc-agent` is a phase-1 POSIX sh one-shot adapter, not a formal JSON-RPC session binary; events and reverse control are handled by `@censorfs/event-exporter`. Released versions keep this clear boundary, and the formal protocol implementation belongs to a later phase. Note that most environment variables are still wiped after sudo `env_reset` — the model, provider, and event-socket travel through **argv** (see `bin/dsh-jsonrpc-agent`). Child Harness configuration, Session persistence, keys, and model logs must reside outside the CensorFS workspace.

After starting the daemon and the Web Harness, type the following in the chat:

```text
/explore 3 Fix the duplicate payment charge issue, keeping the change as small as possible; use the code validation profile
```

You can also run `demos/run-demo.sh` to prepare the three curated projects.

## Direct Commands

These commands are invoked by the arena buttons and can also be typed manually:

```text
/censorfs-preview <run-id> <variant-id>
/censorfs-publish <run-id> <variant-id>
/censorfs-publish <run-id> <variant-id> --force
/censorfs-abort  <run-id> [variant-id]
/censorfs-policy <run-id> <variant-id> <directive>
/branch-graph    [run-id] [--tree]
```

- `--force` is only for a Candidate whose required validation failed, and it requires a second confirmation in the UI. It does not bypass the Head CAS.
- `/censorfs-policy` sends a policy directive to a running variant (`agent.steer`) without restarting the process or calling the model.
- `/censorfs-abort` prefers a graceful cancel over the socket; if the child process does not exit within 3 seconds, it is killed with SIGTERM.

## Configuration Constraints

- `branch` defaults to `main`, which is the project source of truth; the import directory is only the initialization seed, and publishing never writes back to it.
- The command and arguments of `validationProfiles` are always executed as an argv array and are never concatenated into a shell string.
- The exploration tool's `validationProfile` is optional; when it is omitted `defaultValidationProfile` is used, and when neither is set validation is skipped (the variant is recorded as `unvalidated`).
- `childCommand` and validator commands run after the mounter has dropped privileges, with `/workspace` as the current working directory.
- Every Candidate validator uses a read-only View; an attempt to write to the source tree should fail. Build/cache/temp locations that need writing must point to `$TMPDIR`.
- The MVP has no online GC. An unadopted Candidate is logically aborted, but object space needs to be monitored.

## Validation

Pure unit tests that do not depend on a Harness installation:

```bash
cd integrations/deepseek-harness
npm test
```

Assembly tests for the underlying layers:

```bash
cargo test --workspace --all-targets --locked
```

On openEuler real hardware you must also run:

```bash
bash scripts/openeuler-real-smoke.sh
bash scripts/openeuler-multiview-smoke.sh
bash scripts/openeuler-parallel-worlds-smoke.sh
```

Before a release you must also run the full Runner acceptance on the target machine:

```bash
bash scripts/openeuler-namespace-runner-smoke.sh
bash scripts/openeuler-namespace-runner-cgroup-fault-smoke.sh
bash scripts/openeuler-dsh-inprocess-e2e.sh
DSH_REAL_E2E_COMMAND='dsh --profile web <host-specific-real-e2e-invocation>' \
DSH_SESSION_SNAPSHOT=/var/tmp/censorfs-release/session-events.json \
  bash scripts/openeuler-dsh-inprocess-real-e2e.sh
```

The last script does not guess the DSH CLI, credentials, or the Session export method; the caller must provide a real model command and a JSON event snapshot. It verifies that 2–4 Variants have completed `Compare → Publish` and keeps the snapshot as release evidence. The release checklist is in `docs/RELEASE_ACCEPTANCE.md`.

The current Windows development environment can only validate the Rust control plane, event folding, and JSON contracts; real FUSE, mount namespaces, AArch64, and complete DeepSeek model calls must be accepted on an openEuler/Linux target machine. Windows provides no process-only fallback: `branch_explore_inprocess` fails closed because the bwrap/FUSE prerequisites are missing.

`branch_explore_inprocess` registers a real-time `variant-activity` projection for each Variant, showing the read/write/edit/glob/grep/bash timeline. When `maxTokens` is configured, it serves as the total output token budget for this exploration, is divided evenly by the number of Variants, and is passed to each in-process Agent so that parallel exploration cannot exceed the total budget; the value must therefore be at least equal to the number of Variants.

The in-process Runner currently supports only `inProcessMaxDepth: 0|1`; cgroup attribution and reclamation for nested Runners are not yet implemented, and configuring a greater depth is rejected at startup. `/censorfs-policy` and the in-Runner `subagent` tool support only the complete FUSE child path; for in-process exploration they fail closed explicitly. Demos that need runtime re-direction or nested agents must use `branch_explore`.

## Boundary Between the Two Approaches (Deliberately Loosely Coupled)

The two exploration paths share only the common data-plane parts and are otherwise deliberately separated; `src/combined-runtime.js` is the only module that knows both, and every cross-track call gets an explicit error naming the track instead of silently leaking into the other track.

| Layer | FUSE Track (`branch_explore`) | Runner Track (`branch_explore_inprocess`) | Shared |
| --- | --- | --- | --- |
| Executor | Complete child Harness process (`bin/dsh-jsonrpc-agent`) | In-Host Agent + dedicated `runner-process.js` | — |
| Isolation | mount namespace + privilege-dropped owner | mount namespace Runner (tool execution surface) | CensorFS view/ticket/CAS |
| Runtime | `src/runtime.js` + `fuse-provider.js` | `src/namespace-runtime.js` + `runner-*.js` | `censorfs-cli` / `validation` / `events` |
| Exclusive features | preview, `/censorfs-policy`, subagent graph/Git Graph, event-exporter | doctor, isolationSnapshot, Runner tool proxy | Arena commands (publish/abort/validate routed by run mode) |

**Single-track deployment switches** (mutually exclusive; both tracks are enabled by default):

```bash
export CENSORFS_INPROCESS_ONLY=1   # Enable only the Runner track: no FUSE runtime, no childCommand requirement, and the branch_explore tool is not registered
export CENSORFS_FUSE_ONLY=1        # Enable only the FUSE track: no RunnerManager, no environment probing, and the branch_explore_inprocess tool is not registered
```

For configuration key ownership see the header comment of `cordis.patch.yml`; `/explore` uses the **FUSE track** (`fuse`) by default and falls back to `inprocess` only when the FUSE track is disabled (`CENSORFS_INPROCESS_ONLY=1`); explicitly selecting a disabled track is blocked at the command layer.

**Convergence deletion list** (delete according to this table when converging to a single track; the data plane and common parts are retained):

| Convergence Direction | Delete | Keep |
| --- | --- | --- |
| Converge to FUSE (explore) | `src/namespace-runtime.js`, `runner-{manager,process,environment,tool-proxy}.js`, `in-process-provider.js`, `test/runner-*.test.js`, `test/runner-tool-proxy.test.js`, the Runner section of cordis.patch.yml, the `registerInProcessTool` registration block | `runtime.js`, `fuse-provider.js`, `bin/dsh-jsonrpc-agent`, event-exporter, shared common parts |
| Converge to Runner | `src/runtime.js`, `fuse-provider.js`, `bin/dsh-jsonrpc-agent`, `event-exporter/`, the FUSE section of cordis.patch.yml | `namespace-runtime.js`, `runner-*.js`, shared common parts |
| Legacy architecture remnants (already deleted) | ~~`src/in-process-runtime.js`, `src/in-process-path-rewrite.js`, `test/in-process-routing.test.js`, `test/in-process-path-rewrite.test.js`~~ Removed with the merge: the old "in-host subagent + tool argument path rewriting" architecture was superseded by the Runner track, and nothing imports it after the merge (recoverable from git history) | — |

## In-Process Namespace Runner

`branch_explore_inprocess` creates an in-Host child Agent and, before the first prompt, starts, handshakes with, and binds a dedicated `censorfs-mounter → runner-process.js`. `read/write/edit/glob/grep/read_image`, foreground and background `bash`, and `job_list/job_output/job_kill` execute through the Runner against the real `/workspace` of the corresponding View; unknown or unadapted Host-local tools fail closed. The complete child Harness `branch_explore`, the real-time event stream of event-exporter, cancel/update-policy, and the Git Graph UI remain unchanged.

New deployments default to `runnerIsolation.mode=auto` and `minimumLevel=process`. Configurable:

```yaml
runnerIsolation:
  mode: required        # auto | required | process | external
  minimumLevel: lifecycle  # process | lifecycle | resource
  root: /sys/fs/cgroup/censorfs-runners
  stateDir: /run/censorfs/cgroup-state
  memoryMax: '2147483648'
  pidsMax: '256'
  cpuMax: '200000 100000'
```

- `process`: Runner + bubblewrap + process-group best effort.
- `lifecycle`: adds delegated cgroup v2 descendant cleanup.
- `resource`: additionally requires the memory/pids/cpu limits and that all controllers are available.
- `required` below the minimum level fails closed; `auto` reports the degradation. If cgroup launch/readiness fails at runtime, `auto` cleans up the failed Runner, records `isolation-fallback`, and retries once as process.
- With `inProcessOnly: true` the complete child path is unavailable, and `childCommand/provider/model` can be omitted for a pure in-process deployment. The legacy `runnerCgroup` configuration remains compatible.

`/censorfs-doctor` supports `--json`: it outputs a single machine-readable JSON object, where `healthy: true` with exit code `0` means all necessary checks passed, and exit code `1` means not ready or fail closed. It does not start or modify any service. The Runner can be configured with `runnerAuditDir` (or the environment variable `CENSORFS_RUNNER_AUDIT_DIR`, which must be outside the workspace), and lifecycle audits are written to that directory as credential-free JSONL. For troubleshooting steps see `TROUBLESHOOTING.md`, and for security boundaries see `SECURITY.md`.

```text
/censorfs-doctor
```

It checks the existing daemon socket, `censorfs`, `censorfs-mounter`, Node, `bwrap`, `/dev/fuse`, and the configured delegated cgroup v2; it does not start the daemon, create cgroups, write sudoers, or modify systemd or kernel configuration. `/censorfs-doctor --json` can be consumed by monitoring systems; Runner audits can be written as redacted JSONL through `CENSORFS_RUNNER_AUDIT_DIR`. For common failures see `TROUBLESHOOTING.md`, and for security boundaries see `SECURITY.md`.

`/explore` uses `branch_explore` by default (the FUSE track, a complete child Harness process + mount namespace); when you need the cheaper in-process tier (experimental, not yet validated on real hardware), use `/explore --mode inprocess <task>` or explicitly ask the Agent to call `branch_explore_inprocess`. With `CENSORFS_INPROCESS_ONLY=1` only the in-process path is retained.

TEST-ONLY validation scripts:

```bash
bash scripts/openeuler-namespace-runner-smoke.sh
bash scripts/openeuler-namespace-runner-cgroup-fault-smoke.sh
bash scripts/openeuler-dsh-inprocess-e2e.sh
```

These scripts may use only an independent test store/socket/cgroup root; production instances run only `/censorfs-doctor`. For the detailed design and boundaries see `docs/NAMESPACE_RUNNER_DESIGN.zh-CN.md`.
