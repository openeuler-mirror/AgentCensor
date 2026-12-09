# CensorFS × DeepSeek Harness — In-Process Subagent Model

> **⚠️ Historical document**: the "in-host subagent + tool argument path rewriting" architecture described in this
> document has been superseded by the **Namespace Runner model** introduced by the merge of
> `feature/in-process-runner-local` (see "Boundary Between the Two Approaches" in README.md). The path rewriting
> layer and the P0 sandbox patch described here (`in-process-path-rewrite.js`, `in-process-runtime.js`) have been
> removed from the tree and can be found in the git history. This document is retained only as an archive of
> design decisions and measurement records.

> Branch `feature/in-process-subagents`. Beyond the Parallel Worlds MVP (out-of-process child Harness), this
> branch adds the **in-process subagent** model: a subagent is a coroutine inside the host process, created
> through a custom provider of `ctx.subagents`.

## Design in One Sentence

**Logical cwd = the shared router mount point (`/workspace`); the private view mount point = the data path of the host process's fs tools.**

- The plugin opens a ticket/view for each subagent → `censorfs-mounter --no-namespace --target <private mount point>` mounts in place (the data path);
- It lazily ensures the **shared router mount** `/workspace` (trunk = a read-only view of the current branch generation);
- The provider creates the in-process subagent with `meta.cwd = /workspace` (the logical cwd) → the bash sandbox root is anchored at `/workspace`, so the sandbox does not reject `/workspace` writes before FUSE;
- The cwd of the shell process spawned by the subagent is inside `/workspace`, with the environment variable `DSH_SESSION_ID = session.header.id` injected, and the daemon routes by PID to that subagent's view;
- fs tools executed inside the host process (read/write/edit/read_image/glob/grep) use **tool argument layer rewriting** to translate relative paths and `/workspace` absolute paths to the private mount point = the subagent sees only its own view.

## New Components

| Component | Responsibility |
|---|---|
| `src/in-process-provider.js` | In-process provider: `ctx.agents.create({ meta: { ...childSessionMeta(...), cwd: logical cwd (/workspace) } })`, single-turn driving plus result reading; maintains the `sessionKey(header.id)→binding` mapping for path rewriting attribution; calls `registerSession` after creation and before the first followup, and `unregisterSession` after dispose |
| `src/in-process-runtime.js` | Lifecycle: open ticket/view → private in-place mount → run the subagent → Prepare/Abort → unmount the private mount; lazy shared router mount (`ensureRouter`, trunk = read-only view of the current generation); `registerPid`/`unregisterPid`/`pidRoutes` and `registerSession`/`unregisterSession`/`sessionRoutes` control-plane helpers |
| `src/in-process-path-rewrite.js` | **Tool argument layer rewriting**: subscribes to `tools/execute` and translates the fs path fields (relative and `/workspace` absolute) of a bound subagent to the private mount point; bash `workdir` is kept/normalized to `/workspace` (the router target, see the next section); for `write`/`edit` it **appends a per-call sandbox writable-root override** (an ALS frame plus a `sandboxPolicy.resolve` patch that replaces this call's `workspaceRoot` with the private mount point), fixing the P0 issue where fs write operations were rejected by the host file sandbox |
| Tool `branch_explore_inprocess` | One call = one in-process subagent exploring in its own view, producing an immutable Candidate on success (mergeable) |

### New Configuration (Optional, in cordis.patch.yml)

```yaml
      config:
        # ...existing Parallel Worlds configuration...
        inProcessMountRoot: /var/tmp/censorfs-inprocess   # Root directory of private view mount points (fs tool data path)
        inProcessPathRoot: /workspace                     # Convention root (translation source for tool argument layer rewriting)
        inProcessRouterTarget: /workspace                 # Shared router mount point (host workspace, logical cwd)
        ctlCommand: censorfsctl                             # pid/session routing control command; defaults to $CENSORFS_CTL, otherwise derived from $CENSORFS_MOUNTER
```

## Shared Router Mount + Session Routing (the Full Loop of In-Process Identity Routing)

On the first `branch_explore_inprocess`, `InProcessRuntime` **lazily** ensures a **shared router mount**
(`censorfs-mounter --no-namespace --router --target <inProcessRouterTarget>`, default `/workspace`), whose trunk
view = **a read-only view of the current branch generation** (`cli.openGeneration(head.generation_id)`). Concurrent
calls are deduplicated through `routerPromise` and share the same mount; `dispose()` unmounts the router and closes
the trunk view (umount first and then close, so that routing sessions do not receive requests for an already closed view).

**The router mount must be writable at the VFS layer — never pass `--read-only`** (`smoke-inprocess.sh` /
`openeuler-session-router-smoke.sh` do the same and assert in mountinfo that `/workspace` is `rw`): processes routed
to a ticket view must write through `/workspace`; if the kernel marks the whole mount `MS_RDONLY`, every routed write
is blocked. The read-only behavior of the trunk and of unknown pids comes from **the trunk generation view having
`can_write=false` → FuseViewAdapter returns EROFS**, not from the mount itself. After a successful mount the plugin
reads `/proc/self/mountinfo` to **verify that the target is not `ro`**, and if it is `ro` it reports an error and rolls
back (unmount plus close the trunk view).

Each FUSE request on the router is resolved by the caller PID: **explicit pid route → the process's own
`DSH_SESSION_ID` → an ancestor's `DSH_SESSION_ID` (bounded parent-chain fallback, ≤16 levels; covers descendants whose
environment was cleared by `env -i`) → longest-prefix match of the process/ancestor cwd against registered mount_points
→ trunk read-only view**.

- **session key = `session.header.id`** (`sessionKey(session) = String(session?.header?.id ?? session?.id)`): the
  DeepSeek Harness (DSH) shell environment injects exactly `execution.agent.session.header.id`, so the `DSH_SESSION_ID` that the daemon reads
  from `/proc/<pid>/environ` must match the key passed to `registerSession`; `boundSessions` and `bindingForAgent` use
  the same helper.
- The plugin calls `registerSession(sessionId, viewId, mountPoint)` **after the subagent is created and before its first
  followup** (best effort; a failure only logs a warning), and calls `unregisterSession(sessionId)` **after the subagent
  is disposed**.
- The `session-routes` subcommand / `sessionRoutes()` are used for troubleshooting.

### Mount Safety

- Before mounting (for the router target and private mount points alike), first check whether the target is **already a
  mount point** (`mountpoint -q <target>`; when the binary is missing, fall back to parsing field 5 of
  `/proc/self/mountinfo`).
- Already mounted → **refuse** to overwrite the mount and give a clear error: this runtime never silently overmounts, and
  never umounts a mount point it did not mount itself.
- **Never pass `--read-only` for the router mount** (it must be writable at the VFS layer); after mounting, verify that the
  `/proc/self/mountinfo` target is not `ro`; read-only semantics come only from the trunk generation view having
  `can_write=false` → EROFS.
- `dispose()` unmounts only the mounts **created by this runtime** (the router mount recorded in `this.router` plus the
  private mount points in `mounts`).
- **Known limitation (stale mount recovery)**: a stale mount left behind by a daemon/plugin crash cannot be distinguished
  from a foreign mount, and the plugin does not take it over automatically; manual recovery is required (for example
  `umount /workspace`, or cleanup according to `/proc/self/mountinfo`), after which a retry succeeds.

## Tool Argument Layer Rewriting (In-Process Identity Routing) — the Answer to Absolute/Relative Path Blind Spots

An in-process subagent is a host coroutine: fs tools executed inside the host process share the host PID, so `pid
routing` cannot distinguish them by PID; the session cwd is `/workspace` (the router), and `/workspace` reads and writes
by the host PID land on the read-only trunk. **Tool argument layer rewriting** solves this at the tool execution entry
point:

- Before executing a tool body, the DSH tool registry emits a `tools/execute` **waterfall** event whose payload is a
  `MutableToolRunContext` (`arguments` can be replaced as a whole) and which carries `exec.agent` (the caller identity);
  the event is routed by agent scope, and **a plugin subscribing on a scope-free ctx receives calls from all agents**.
- Plugin listener: `provider.bindingForAgent(exec.agent)` looks up `sessionKey→binding` (registered when the subagent was
  created) → on a hit, rewrite the arguments → `next()`.
- **Explicitly by tool field table** (`TOOL_PATH_POLICY`), with no whole-field-name scanning:
  - **fs tools** (`file_path` of read/write/edit/read_image), **`path` of glob/grep**, and **`pattern` of glob**: both
    `/workspace` (`<root>`) absolute values and **relative values** are translated to the private mount point; a relative
    value goes through `path.resolve` plus a prefix check, and a value whose `..` escapes the private mount point is not
    rewritten (it is kept as-is); absolute paths outside `/workspace` are left untouched; **grep's `pattern` (a regular
    expression) is never touched**.
  - **bash `workdir`**: keeps the **logical `/workspace` semantics** (the default = the session cwd = `/workspace`; a
    relative value is normalized under `/workspace`; a `/workspace` prefix is kept as-is; a `..` escape is not rewritten;
    it is never translated to the private mount point) — the derived shell starts inside the shared router, the sandbox
    root (= the session cwd = `/workspace`) permits it, and the daemon then routes that shell's PID to the subagent view
    by `DSH_SESSION_ID` (or an ancestor's); the private mount point is only the data path of the host process's fs tools.
  - Tools not listed, and fields not listed for a listed tool, pass through unchanged.
- Unbound sessions (parent agents) and paths embedded in the bash command string are never touched (the latter is covered
  by the sandbox cwd anchoring plus `DSH_SESSION_ID` routing).
- **Invisible to the model**: `tool/call` records the original value written by the model, while the tool actually executes
  on the rewritten path.

### fs Write Sandbox Override (P0 Fix)

The rewritten real path is under the private mount point, while the `workspace-write` boundary of the DSH file sandbox is
**the session cwd = the logical `/workspace` (the router target)** — the real path falls outside the writable root, so
`write`/`edit` are always rejected (`FS_SANDBOX_DENIED`; in measurements the subagent could only fall back to writing with
a bash heredoc). Read operations are unaffected.

The fix (pure plugin implementation, `src/in-process-path-rewrite.js`):

- The file sandbox policy is resolved **per call**: the product of `sandboxPolicy.resolve({ session })` is passed along
  with `writeText`/`editText` all the way to `checkedTarget`, and any target under the `policy.workspaceRoot` prefix is
  allowed.
- For `write`/`edit` calls, the plugin wraps `next()` in an AsyncLocalStorage frame (carrying the private mount point) and
  monkey-patches the shared `sandboxPolicy` service instance's `resolve` once: inside the frame it replaces the resolved
  `workspaceRoot` with the mount point while keeping `mode`/`sessionId` as they are (the escalated approval flow is
  unaffected).
- **Strictly limited scope**: the frame wraps only this one `write`/`edit` call of a bound subagent — bash and the other
  tools are still resolved against the logical `/workspace` (the bash sandbox root is unchanged, and the pid routing path
  is unaffected); resolution without a frame is unchanged field by field.
- **Only narrows, never widens**: the writable root changes from `/workspace` to the smaller private mount point, and
  targets that were not rewritten (absolute paths outside the convention root) are still rejected.
- The `sandboxPolicy` service instance is captured by tool-fs/tool-bash at construction time, so providing it later has no
  effect and it must be patched in place; the patch has a symbol-based idempotency guard; when the service is absent in an
  older composition, it silently degrades to the pre-fix behavior.

This is a pure plugin implementation (`ctx.on('tools/execute')`) with **zero changes to deepseek-harness**; the mechanism
has already been validated by DSH built-in policies (checkpoint/timeout policy) using the same event.

## PID Routing (Mechanism B) — Already Landed in the CensorFS Core and Validated on Real Hardware

- **CensorFS** (the Rust changes on this branch):
  - `censorfs-mounter` gains `--no-namespace`/`--target` (in-place mount), `--router` (routing session), and an optional command;
  - `NamespaceConfig::validate` is relaxed to allow any absolute mount target;
  - the daemon gains `PidViewTable` (pid→view) plus the control-plane `register-pid`/`unregister-pid`/`pid-routes` and the privileged handshake `ATTACH_ROUTER`;
  - the data-plane `RouterViewAdapter`: routes by looking up the table with the caller PID carried by the FUSE request (unregistered → trunk view), and all view adapters force zero TTL (to avoid kernel dcache crossing views under a single mount).
- **Real-hardware validation** (openEuler 24.03 AArch64, following the approach of `scripts/smoke-inprocess.sh`): an
  unregistered process reading `/workspace` → trunk content; a registered PID writing/reading `/workspace` → lands on its
  own ticket view; unregistered processes still see the trunk (isolation holds); in-place mounting plus a command writing
  to a view does not affect the trunk.

### Automatic Attribution on the DSH Side (Not Yet Integrated; Belongs to the deepseek-harness Repository)

For processes spawned by an in-process subagent to be **automatically** registered to the correct view, `dsh-subprocess-local`
in DSH needs a spawn attribution hook (emitting a `subprocess/spawned { pid, agentId }` event); the plugin listens for it,
synthesizes `pid → view`, and pushes it to the daemon through `register-pid`. The change points are:

`packages/subprocess/subprocess-local/src/index.ts`:

```ts
// Add a field and methods to LocalSubprocessRuntime:
attribution = new Map<number, { agentId: string; startedAt: number; argv0: string; kind: 'spawn' | 'terminal' }>()

/** In spawn()/spawnTerminal(), when the process is created: */
const owner = this.ctx.get('agents')?.currentInitiator?.()  // AsyncLocalStorage: the currently initiating subagent
if (owner !== undefined) {
  handle.ownerAgentId = owner.id
  this.attribution.set(handle.pid, { agentId: owner.id, startedAt: Date.now(), argv0: spec.argv[0], kind: 'spawn' })
  this.ctx.emit('subprocess/spawned', { pid: handle.pid, agentId: owner.id, argv0: spec.argv[0], kind: 'spawn' })
}
// On release:
this.attribution.delete(handle.pid)
this.ctx.emit('subprocess/exited', { pid: handle.pid })

// Query API (optional):
ownerOf(pid: number) { const e = this.attribution.get(pid); return e === undefined ? undefined : { ...e } }
listAttributed() { return [...this.attribution.entries()].map(([pid, e]) => ({ pid, ...e })) }
```

The plugin-side listener:

```js
ctx.on('subprocess/spawned', async ({ pid, agentId }) => {
  const viewId = bindings.get(agentId)          // agentId → view (plugin registry)
  if (viewId !== undefined) await runtime.registerPid(pid, viewId)
})
ctx.on('subprocess/exited', async ({ pid }) => { await runtime.unregisterPid(pid) })
```

## Installing Peer Dependencies (the `link:` Trap of `dsh plugin add`, Must Read)

`dsh plugin --profile <p> add <plugin directory>` uses pnpm underneath, and a directory installation defaults to **`link:`
(a symbolic link)**. Node ESM resolves bare imports from the **real path** of the link (the plugin directory itself), and
there is no `node_modules` next to the plugin directory, so startup fails immediately:

```text
Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@deepseek-ai/dsh-llm'
  imported from .../integrations/deepseek-harness/src/index.js
```

The fix (measured on openEuler 24.03 / DSH 0.1.5-rc.2 / pnpm 11.22.0):

```bash
P=~/.dsh/profiles/headless   # Substitute your own profile
cd "$P"
# 1) Switch to file: (copy semantics); the plugin lands in the profile's node_modules, so peers resolve from the profile tree
pnpm remove @censorfs/deepseek-harness
pnpm add "file:/absolute/path/integrations/deepseek-harness"
# 2) Add the missing peers (install whichever are missing; in mainland China you can add --registry=https://registry.npmmirror.com)
pnpm add @deepseek-ai/dsh-sdk-client@0.1.5-rc.2
pnpm add @deepseek-ai/dsh-sdk-protocol@0.1.5-rc.2
```

After installation, confirm with an entry import probe (expect `ENTRY_IMPORT_OK`):

```bash
node --input-type=module -e "
import { realpathSync } from 'fs';
import { createRequire } from 'module';
const require = createRequire(import.meta.url);
const real = realpathSync(require.resolve('@censorfs/deepseek-harness/package.json'));
const dir = real.replace('/package.json','');
import('file://' + dir + '/src/index.js')
  .then(() => console.log('ENTRY_IMPORT_OK'))
  .catch((e) => console.log('FAIL', String(e.message).slice(0, 200)));
"
```

A note on versions: the plugin's peerDependencies pin `0.1.0-rc.7`, while rc.8 loads and runs correctly in measurements
(just install the missing peers at the same version as the runtime). Note that a `file:` installation is a **copy**, so
after changing the plugin source you must re-run `pnpm add file:...` to refresh it.

## Validation

```bash
# Rust (real hardware)
cargo check --workspace && cargo test -p censorfs-core          # Includes pid/session routing control-plane unit tests
cargo build --release
bash scripts/openeuler-inprocess-smoke.sh                      # Real-machine FUSE smoke test (routing + in-place mounting)
bash scripts/openeuler-session-router-smoke.sh                 # Zero-model Session Router smoke test (env/cwd/parent-chain attribution)

# JS (local machine, requires node)
npm install && npm test                                        # Existing tests + in-process-runtime unit tests
```

### Measurement Status (openEuler 24.03 AArch64, v2)

- **Rust (v2 core)**: `cargo check --workspace` ✅; unit tests session 5/5, pid 3/3, fuse adapter 4/4 (including stat
  parsing and the **bounded parent-process chain boundary**) ✅; `cargo build --release` ✅ (host rustfmt unavailable).
- **Zero-model Session Router smoke test** (`scripts/openeuler-session-router-smoke.sh`) ✅ SMOKE PASSED: attribution by
  the env `DSH_SESSION_ID` (bash + python absolute `/workspace` reads and writes), cwd longest-prefix fallback, **parent
  process chain fallback** (an env-cleared grandchild process), read-only trunk for unknown pids (write returns EROFS),
  fallback after unregister, and control-plane negative cases (unknown view / relative mount-point / empty session id).
- **JS plugin unit tests**: 41/41 (censorfs-cli 1 + events 2 + path-rewrite 25 + in-process-routing 13).
- **Paid spawn absolute-path e2e** (`scripts/e2e-spawn-abs-path.sh`) ✅: runId
  `inprocess-f454d090-4aaf-45bb-8a1b-7b3d73789a89` / viewId `c6648886-c896-434c-8eac-c1bc00cd0450` /
  ticketId `4de89c50-9201-4d30-bee5-29262b9077aa` / candidateId `c7c4bb39-bf13-4fd1-bd66-ea1e688c8441` /
  child session / SID `f437bf4b-9413-47a2-b11e-8ca411a4b905`. The subagent made only one bash call, whose command was
  `python3 -c 'import os;open("/workspace/abs-e2e.txt","w").write("router-e2e-marker");print("SID="+os.environ["DSH_SESSION_ID"])'`
  (bash calls = 1, read/write/edit calls = 0, tool errors = 0, EROFS = 0, the archive header cwd = `/workspace` and the
  header id = the printed SID); after DSH exited, both the `/workspace` routing mount and the session routes were reclaimed
  (the router was unmounted and `session-routes` no longer contained the subagent session id, so the provider dispose
  unregistration took effect); in the candidate's read-only mount the content of `abs-e2e.txt` was **exactly**
  `router-e2e-marker`.

### Measurement Status (Retest on openEuler 24.03 AArch64 After the fs Write Sandbox Override Fix)

- **Installation fix**: the `link:` trap of `dsh plugin add` was validated following the process in the "Installing Peer
  Dependencies" section (`file:` reinstall plus installing `dsh-sdk-client`/`dsh-sdk-protocol`), and the entry import probe
  reported `ENTRY_IMPORT_OK`.
- **Forced fs tool code-change e2e**: 6 tool calls by the subagent (read×2 + **edit×2** + bash×2, with bash running
  unittest using only `/workspace` as workdir) — **isError = 0, real sandbox rejections = 0, EROFS = 0**; before the fix,
  edit/write in the same scenario were both rejected by the host sandbox (the subagent could only fall back to writing with
  a bash heredoc).
- edit modifying `/workspace/payment.py` directly landed in the view → the candidate's read-only validation ran unittest OK →
  `censorfsctl publish` (CAS) moved head_seq from 0 to 1 → the main content contained the fix and unittest ran OK → after
  exit, session-routes was empty and the censorfs mount count returned to 0.

- **Honest limitations (retained)**: background process-tree cleanup remains unhandled (unregistration of the spawn PID in
  `run.dispose` is unverified); while the routing mount is alive the host `/workspace` is shadowed (unattributed writes fall
  back to the read-only trunk → EROFS; for deployment constraints see §7.1.6e-13 of the detailed design); **the trunk
  snapshot is stale** (fixed when the routing session mounts it, and not refreshed after a publish until the session is
  rebuilt); routing is **cooperative attribution rather than a security boundary** (the environment can forge
  `DSH_SESSION_ID` to impersonate someone else's session).
