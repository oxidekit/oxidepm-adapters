# Rolling upgrades

For a worked example with the approval commands, see
[Roll out an upgrade one instance at a time](../docs/recipes/roll-out-an-upgrade-one-instance-at-a-time.md).

## What the manifest allows

The adapter may restart apps that opted in (`[apps.adapters.runs-upgrade]`) and
are not protected, and read status. It may replace files under the directory you
run it in. The lifecycle level would also allow stop and reload, and the code
sends neither. The adapter cannot start apps, delete apps, or change policy.

## Write an upgrade spec

Give each app its own target file. Add an empty `[apps.adapters.runs-upgrade]`
table to the app's configuration to opt in. For a cluster, name each registered
instance that has a separate target file. Run the command from the project
directory that contains the spec, targets, and artifacts.

Save a spec like this as `upgrade.toml`. Set `new_sha256` to the output digest
from `sha256sum dist/worker`.

```toml
name = "workers"
new_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
gate_secs = 60
stable_secs = 10

[[instances]]
app = "worker-east"
target = "east/worker"
artifact = "dist/worker"

[[instances]]
app = "worker-west"
target = "west/worker"
artifact = "dist/worker"
```

List up to 32 instances in rollout order in a spec of at most 128 KiB. Use the
exact file each app runs. An upgrade name starts with a lowercase letter or
digit and uses up to 64 lowercase letters, digits, hyphens, or underscores.
`gate_secs` defaults to 60 and accepts 5–600 seconds. `stable_secs` defaults to
10 and accepts 1–120 seconds. The failure limit is fixed at one.

Preflight checks each artifact against the new SHA-256 and reads the current
SHA-256 of each target. A matching target is marked skipped. Target files must
be regular files. Symlink targets, shared target files, and occupied staging or
backup paths are refused. Each app must be running and eligible for the adapter
to restart it.

## Plan, approve, and run

Preview the plan without changing the apps or files.

```sh
oxidepm runs-upgrade rolling upgrade.toml
```

Request approval. Copy the printed ID into the next two commands in place of
`APPROVAL_ID`. Approve from a terminal and run the approved plan from the same
project directory.

```sh
oxidepm runs-upgrade rolling upgrade.toml --request
oxidepm approvals approve APPROVAL_ID
oxidepm runs-upgrade rolling upgrade.toml --approval APPROVAL_ID
```

The approval binds the upgrade name, new SHA-256, ordered app names, resolved
target paths and their current SHA-256 values, and both gate times. The adapter
rebuilds the plan and claims the single-use approval before changing files.
An explicit `--dry-run` can preview the plan. Approval commands require a live
human invocation.

## Restart, health gate, and rollback

For each instance, the adapter stages and verifies the new file beside the old
one. It saves the old file as `target.prev-NAME`, installs the new file, and asks
OxidePM to restart the app. The adapter polls the daemon once a second. The app
must stay running and healthy with the same restart count for the stability
window. With no configured health check, the gate checks process state and
restart count only. The plan and journal report this as `gate: process-only`.

The daemon permits five mutating requests per minute with a burst of ten and
also applies a per-app restart cooldown. A rate-limited restart is retried at
15-second intervals while there is time left in that attempt. Allow room for
both a rate-limit wait and the requested stability window.

The first failed gate ends the rollout. The adapter restores the previous file,
restarts the app when needed, and checks it again. Earlier successful instances
keep their new versions. The adapter leaves the remaining targets unwritten.
The previous file for each successful upgrade stays on disk. The result
prints the removal command for when you no longer need that backup.

## Read the result

Use status from any directory to inspect the last rollout by name.

```sh
oxidepm runs-upgrade status workers
oxidepm --json runs-upgrade status workers
```

The rollout and status reports start with one of these lines.

- `ALL UPGRADED` means every instance passed its gate or already matched the requested version.
- `PARTIAL: N upgraded, M rolled back, K untouched` counts those outcomes so far. An installed file awaiting its gate or rollback appears separately as `pending`.
- `FAILED` means a file operation failed or the on-disk files disagree with the journal.

The rows follow the spec order. Each shows `upgraded`, `rolled_back`,
`untouched`, `skipped`, `pending`, or `failed`, the first eight digits of both
SHA-256 hashes, and the app state from the current daemon snapshot. The JSON
result includes the same summary and rows. Exit code 0 means all upgraded,
1 means partial or failed, and 2 means incorrect command usage. Status reads
the journal and files without changing them.

## Resume an interrupted rollout

A stop signal lets any active rename pair finish and records the interruption.
If the adapter is killed, the journal and files are used to locate the
interrupted instance. An unfinished rollout refuses another `rolling` command
with the same upgrade name.

Use the original spec from the same project directory. Request a fresh
approval with a subject beginning with `RESUME`, approve in a terminal, then
apply it. Replace `APPROVAL_ID` with the newly printed ID.

```sh
oxidepm runs-upgrade resume upgrade.toml --request
oxidepm approvals approve APPROVAL_ID
oxidepm runs-upgrade resume upgrade.toml --approval APPROVAL_ID
```

Resume requires the same new SHA-256 and ordered instances. The approval binds
the hashes observed during resume preflight. A passed instance stays in place.
If the verified new file is already installed, the adapter checks it without
copying it again. It restarts the app if that step is still outstanding. If
the rename pair was interrupted, it can install the verified staged file next
to the saved previous file. If a gate fails during resume or already failed
before interruption, the rollback rule still ends the rollout.

When status shows `failed`, inspect the named target, previous file, and staged
file. Check their full SHA-256 values against the original plan and journal.
If the previous file still holds the verified old contents and the target
needs restoring, use the manual recovery instructions printed after a failed
rollback. Once you have verified and restored the intended target, restart
the app and check its health in OxidePM before starting another rollout.
Journals created before full rollout plans were recorded require manual
inspection and recovery.

The upgrade was integration-tested with fixture apps. It has not been run on
a production service.
