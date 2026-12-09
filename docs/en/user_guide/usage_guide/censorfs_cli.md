# CensorFS Command Manual

`censorfs` is a multi-call program intended for feature demonstrations and operational checks. The following two forms are entirely equivalent:

```bash
censorfs ls --branch main /
censorfs-ls --branch main /
```

Every `censorfs-*` name is a symbolic link to the same `censorfs` binary; business logic is never duplicated. File commands operate directly on the `ViewEngine` inside the daemon over a Unix socket and do not create a FUSE mount; for how to test against a real agent `/workspace`, see [openEuler Kunpeng Build and Deployment](../../../../CensorFs/docs/OPENEULER_AARCH64.md).

## 1. Startup Order

An instance involves three paths:

| Name | Example | Purpose |
|---|---|---|
| Import directory | `/data/censorfs-demo/import` | Read-only during initialization, to form the first Generation |
| Storage directory | `/data/censorfs-demo/.censorfs` | Stores generations, objects, branches, Tickets, the Journal, and so on |
| Control socket | `/data/censorfs-demo/control.sock` | Unix socket between the CLI and the daemon |

The correct order is: prepare the import directory, initialize the instance, start the daemon, and run online commands.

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
test -S "$CENSORFS_SOCKET"

censorfs-info
censorfs-branch-list
censorfs-head main
```

`/data/censorfs-demo` must reside on a local XFS or ext4 file system. You can check with `stat -f -c %T /data`; the output should be `xfs` or `ext2/ext3`.

Stop the daemon when testing is finished:

```bash
kill "$CENSORFS_DAEMON_PID"
wait "$CENSORFS_DAEMON_PID" 2>/dev/null || true
```

These commands do not create a FUSE mount, so there is no need to run `fusermount`. Nor does a normal daemon restart require you to delete a stale socket manually; the daemon checks for and replaces an old socket file that no process is listening on.

## 2. Why `censorfs info` Reports a Missing Socket

`censorfs-info` is an online command and does not start the daemon automatically. The following error usually means the CLI cannot find the control socket; it does not mean that generation data has been lost:

```text
censorfs: IoError: No such file or directory (os error 2)
```

Check the following in order:

```bash
printf 'storage: %s\n' "$CENSORFS_STORAGE_ROOT"
printf 'socket:  %s\n' "$CENSORFS_SOCKET"
test -S "$CENSORFS_SOCKET" && echo 'socket exists' || echo 'socket missing'
pgrep -af 'censorfs-daemon|censorfs daemon|censorfsd'
tail -100 "$CENSORFS_DEMO_ROOT/daemon.log"
```

Common causes:

- Only `censorfs-init` has been run and `censorfs-daemon` has not been started yet;
- The daemon exited because of an argument, lock, or disk problem;
- The CLI and the daemon use different `CENSORFS_SOCKET` values;
- A new terminal has not set the environment variables again.

Setting `CENSORFS_STORAGE_ROOT` and `CENSORFS_SOCKET` explicitly for every instance is recommended. If you do not set them, the storage directory defaults to `.censorfs` in the current directory and the socket defaults to `control.sock` in the parent directory of the storage directory.

## 3. Global Options

```bash
censorfs [GLOBAL_OPTIONS] <subcommand> [COMMAND_OPTIONS]
```

| Option | Meaning |
|---|---|
| `--storage-root DIR` | Overrides `CENSORFS_STORAGE_ROOT` |
| `--socket PATH` | Overrides `CENSORFS_SOCKET` |
| `--json` | Makes metadata commands output JSON |
| `--request-id UUID` | Specifies a retryable request ID for compound operations |

For example:

```bash
censorfs --storage-root /data/censorfs-demo/.censorfs \
  --socket /data/censorfs-demo/control.sock info --json
```

To view help:

```bash
censorfs --help
censorfs write --help
censorfs-merge --help
```

## 4. Command Overview

| Subcommand | Multi-Call Name | Daemon |
|---|---|---:|
| `censorfs init` | `censorfs-init` | Not required |
| `censorfs daemon` | `censorfs-daemon` | Starts the daemon |
| `censorfs info` | `censorfs-info` | Required |
| `censorfs branch-create` | `censorfs-branch-create` | Required |
| `censorfs branch-list` | `censorfs-branch-list` | Required |
| `censorfs head` | `censorfs-head` | Required |
| `censorfs explore` | `censorfs-explore` | Required |
| `censorfs ls`, `cat` | `censorfs-ls`, `censorfs-cat` | Required |
| `censorfs write`, `mkdir`, `rm`, `mv` | The corresponding `censorfs-*` | Required |
| `censorfs commit`, `abort` | The corresponding `censorfs-*` | Required |
| `censorfs diff`, `generation` | The corresponding `censorfs-*` | Required |
| `censorfs merge` | `censorfs-merge` | Required |
| `censorfs fsck` | `censorfs-fsck` | The daemon must be stopped |

## 5. Initialization and Service Status

### `init`

```bash
censorfs-init --import-root DIR [--branch NAME]
```

It recursively reads the regular files and directories in the import directory and creates the initial Generation and branch. The storage directory must not be initialized yet; run this only once per instance.

```bash
censorfs-init --import-root /data/censorfs-base --branch main
```

### `daemon`

```bash
censorfs-daemon
```

The daemon takes exclusive ownership of the storage instance, performs startup recovery, and listens on the control socket. Two daemons cannot run on the same storage directory at the same time, and fsck cannot run while the daemon is running.

### `info`

```bash
censorfs-info
censorfs-info --json
```

Shows the instance ID, format version, and recovery mode. It requires the daemon to be listening on the socket.

## 6. Branches and Generations

To list branches:

```bash
censorfs-branch-list
censorfs-branch-list --json
```

To create a branch from the current Head of `main`:

```bash
censorfs-branch-create experiment --from main
```

To view a branch Head:

```bash
censorfs-head experiment
censorfs-head experiment --json
generation=$(censorfs-head experiment --generation-only)
```

To view the Generation type, its parents, and the number of Manifest entries:

```bash
censorfs-generation "$generation"
censorfs-generation "$generation" --json
```

To compare two Generations:

```bash
censorfs-diff LEFT_GENERATION RIGHT_GENERATION
censorfs-diff LEFT_GENERATION RIGHT_GENERATION --json
```

The diff is sorted by path and reports additions, deletions, and content, metadata, or type changes.

## 7. Private Exploration and File Commands

### Create a Ticket

```bash
censorfs-explore BRANCH
ticket=$(censorfs-explore BRANCH --id-only)
```

The high-level `explore` creates a Tx and a Ticket automatically and enforces a one-to-one mapping between Tx and Ticket. The Ticket captures the current branch Head, and subsequent writes are visible only to that Ticket until the commit.

### Read Different Views

`ls` and `cat` must select exactly one selector:

```bash
censorfs-ls --branch main /
censorfs-ls --ticket "$ticket" /
censorfs-ls --generation "$generation" /
censorfs-ls --candidate "$candidate" /

censorfs-cat --branch main /hello.txt
censorfs-cat --ticket "$ticket" /hello.txt
censorfs-cat --generation "$generation" /hello.txt
```

Logical paths must start with `/`. The Branch, Generation, and Candidate selectors are read-only; the Ticket selector can see the uncommitted Upper.

### Modify the Ticket

To write or replace a regular file in its entirety:

```bash
censorfs-write --ticket "$ticket" /note.txt --text 'hello'
censorfs-write --ticket "$ticket" /input.bin --from ./input.bin
producer | censorfs-write --ticket "$ticket" /stream.bin --stdin
```

Exactly one of `--text`, `--from`, and `--stdin` must be specified. The content of a single file is limited to 1 MiB; this limit applies only to the demonstration RPC and does not represent the file size limit of the FUSE data plane.

Directory and path operations:

```bash
censorfs-mkdir --ticket "$ticket" /results
censorfs-mv --ticket "$ticket" /note.txt /results/note.txt
censorfs-rm --ticket "$ticket" /results/note.txt
censorfs-rm --ticket "$ticket" /results
```

Deleting a directory requires the directory to be empty. Modification commands accept only a Ticket that is owned by the current Unix UID and whose state is `OPEN`.

## 8. Commit and Abort

### `commit`

```bash
censorfs-commit TICKET [--message TEXT]
generation=$(censorfs-commit TICKET --message 'approved' --generation-only)
```

A high-level commit performs the following automatically:

```text
Prepare -> Candidate -> Publish -> Close Tx
```

If another commit has already advanced the same Branch Head, CAS returns `HeadChanged` instead of overwriting the new Head.

A complete example:

```bash
censorfs-branch-create agent-a --from main
ticket=$(censorfs-explore agent-a --id-only)

censorfs-cat --branch agent-a /hello.txt
censorfs-write --ticket "$ticket" /hello.txt --text 'changed privately'
censorfs-cat --ticket "$ticket" /hello.txt

# The stable branch still has the old content before the commit
censorfs-cat --branch agent-a /hello.txt

generation=$(censorfs-commit "$ticket" \
  --message 'agent-a result' --generation-only)
censorfs-head agent-a
censorfs-generation "$generation"
censorfs-cat --branch agent-a /hello.txt
```

### `abort`

```bash
censorfs-abort TICKET
```

It aborts the Ticket and the associated high-level Tx. The Branch Head and the stable content are unchanged; that Ticket can no longer be written to or committed afterward.

## 9. Three-Way Merge

To check only whether a merge is possible, without writing to disk:

```bash
censorfs-merge source --into target --check
```

To perform the merge:

```bash
censorfs-merge source --into target --message 'merge source into target'
```

Merge uses the unique nearest common ancestor:

- Source unchanged: keep Target;
- Target unchanged: take Source;
- Both sides produce the same result: take it directly;
- The same path produces different results, a directory is deleted while a descendant is modified, or a file/directory type changes: report a conflict;
- No automatic line-level text merge is performed;
- On conflict, no Generation is created and the Target Head is not moved;
- The parent order of a successful Generation is fixed as `[target_head, source_head]`.

A conflict-free example:

```bash
censorfs-branch-create source --from main
censorfs-branch-create target --from main

source_ticket=$(censorfs-explore source --id-only)
target_ticket=$(censorfs-explore target --id-only)

censorfs-write --ticket "$source_ticket" /source.txt --text 'source'
censorfs-write --ticket "$target_ticket" /target.txt --text 'target'
censorfs-commit "$source_ticket" --message 'source change'
censorfs-commit "$target_ticket" --message 'target change'

censorfs-merge source --into target --check
censorfs-merge source --into target --message 'merge demo'
censorfs-ls --branch target /
```

## 10. Idempotent Retries

`explore`, `commit`, `abort`, and `merge` are compound operations. When the client needs to retry safely after a timeout or a disconnect, it should explicitly save a request ID:

```bash
request_id=$(cat /proc/sys/kernel/random/uuid)
censorfs --request-id "$request_id" \
  commit "$ticket" --message 'retryable commit'
```

When the result is unknown, retry with the same request ID and exactly the same operation:

```bash
censorfs --request-id "$request_id" \
  commit "$ticket" --message 'retryable commit'
```

The daemon returns the same result as the first operation and does not move the Head again. The same request ID must not be reused for a different operation or for different arguments.

## 11. Offline fsck

Stop the daemon first:

```bash
kill "$CENSORFS_DAEMON_PID"
wait "$CENSORFS_DAEMON_PID" 2>/dev/null || true
```

Read-only check:

```bash
censorfs-fsck
censorfs-fsck --json
```

Explicit safe repair:

```bash
censorfs-fsck --repair
```

`--repair` can truncate a corrupt Journal tail, select a valid A/B slot, complete Receipts/associations/request results that can be derived, and abort open Tickets that have no Candidate. It does not repair corrupt objects, rewind the Head, or delete orphan objects.

| Exit Code | Meaning |
|---:|---|
| 0 | The instance is clean, or has been fully and safely repaired |
| 1 | Unrepaired problems remain |
| 2 | An argument, instance lock, or I/O error |

After fsck completes you can restart the daemon with the same storage directory and socket.

## 12. Common Errors

### `instance already locked`

A daemon or an fsck run is already active on the same storage directory. Stop the existing process before starting a second daemon, and stop the daemon before running fsck.

### `backing filesystem ... is not XFS/ext4`

The persistent directory is not on a supported local file system. Migrate the entire instance to local XFS/ext4; disabling the check does not make an unsupported backing store production-ready.

### `only an OPEN ticket can create a writable view`

The Ticket has already been prepared, published, or aborted, or it was safely aborted during recovery. Run `censorfs-explore BRANCH --id-only` again to create a Ticket.

### `HeadChanged`

After the Candidate was built, the target Branch Head was advanced by another commit. Create a new exploration from the latest Head, or put the changes on a separate branch and Merge explicitly.

### `merge conflicts`

Source and Target produced incompatible results for the same path. Resolve the content manually in a new Ticket according to the conflict list and commit again; CensorFS does not perform automatic text merging.

### `file content exceeds the 1 MiB test RPC limit`

The readable file commands are only for demonstrating the core logic. Large files and real workloads should be validated through the FUSE `/workspace` data plane.

## 13. Scenario Scripts

Complete the release build first and make sure `target/release` is on `PATH`:

```bash
export PATH="$PWD/target/release:$PATH"
```

Then run the following on a local XFS/ext4 data disk:

```bash
CENSORFS_DEMO_PARENT=/data bash scripts/demo-two-branch-isolation.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-merge.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-abort.sh
CENSORFS_DEMO_PARENT=/data bash scripts/demo-crash-fsck.sh
CENSORFS_DEMO_PARENT=/data bash scripts/openeuler-parallel-worlds-smoke.sh
```

The first four scripts validate, respectively: private view isolation and independent publishing across two branches, conflict-free and conflicting Merge, single-branch Abort, and fsck checking and safe recovery after the daemon is `SIGKILL`ed. `openeuler-parallel-worlds-smoke.sh` additionally mounts three same-Head Variants simultaneously through real FUSE on AArch64 hardware, and exercises Bash/`rg`, read-only Candidate verification, single-champion Publish, the stale check, and Abort of the failed world. When the scripts finish they print the retained test directories and the daemon log location.

## 14. Harness Variant Machine Interface

The following commands always output a stable JSON envelope: `{"ok":true,"result":...}` on success, or `{"ok":false,"code":"HeadChanged","error":"..."}` with a non-zero exit code on failure. The caller must persist the top-level request ID; compound steps use it inside the daemon to derive deterministic child request IDs.

```bash
head_json=$(censorfs --json head main)
generation=$(jq -r .generation_id <<<"$head_json")
head_seq=$(jq -r .head_seq <<<"$head_json")
run_id=demo-run
variant_id=minimal

censorfs --request-id "$(cat /proc/sys/kernel/random/uuid)" variant-open \
  --branch main \
  --expected-generation "$generation" \
  --expected-head-seq "$head_seq" \
  --run "$run_id" --variant "$variant_id"
```

`variant-open` returns the Tx, the Ticket, the writable View, the owner UID/GID, and the original Head. The complete worker should be started by `censorfs-mounter` with that View; do not merely replace the Harness's `ctx.fs`.

Close and freeze the world after the worker exits:

```bash
censorfs --request-id "$prepare_request_id" variant-prepare \
  --ticket "$ticket" --view "$view" \
  --run "$run_id" --variant "$variant_id" \
  --timeout-ms 30000 --max-diff-file-bytes 262144
```

The result contains the Candidate, the Generation, the path diff, and the unified text diff. Binary files, single files over the limit, responses over the total limit, non-files, and type changes return only a type, size, and digest summary without embedding content.

Candidate verification or preview uses a one-shot read-only View:

```bash
censorfs candidate-view-open --candidate "$candidate"
censorfs view-close --view "$candidate_view"
```

When the user adopts a champion, publish with CAS against the original Head; if the Head has already changed, `HeadChanged` is returned and the Candidate is preserved:

```bash
censorfs --request-id "$publish_request_id" variant-publish \
  --candidate "$candidate" \
  --expected-generation "$generation" --expected-head-seq "$head_seq" \
  --decision-id "session-42:user-choice" \
  --run "$run_id" --variant "$variant_id"
```

For failures, cancellations, timeouts, and unadopted plans, retry `variant-abort` with the same request ID; it tolerates an already closed View and aborts the Ticket/Candidate/Tx in order:

```bash
censorfs --request-id "$abort_request_id" variant-abort \
  --ticket "$ticket" --view "$view" \
  --run "$run_id" --variant "$variant_id"
```

For the complete DeepSeek Harness bundle, installation instructions, arena UI, and the three demonstration projects, see [`integrations/deepseek-harness/README.md`](../../../../CensorFs/integrations/deepseek-harness/README.md).
