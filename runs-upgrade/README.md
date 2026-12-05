# Rolling upgrades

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

A failed gate restores the saved file, restarts the app, checks it again, and
ends the rollout. Earlier successful instances keep their new versions.
If the rollback fails, the result includes the reason and manual recovery
commands. After success the previous file stays on disk until you remove it.
The result prints the command for removing each retained file once you no
longer need it.

The status command shows the latest journal entry and its file path.

```sh
oxidepm runs-upgrade status workers
```

The adapter works on one machine. Interruption recovery and resuming an upgrade
after interruption are manual.

The upgrade was integration-tested with fixture apps. It has not been run on
a production service.
