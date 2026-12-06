# Roll out an upgrade one instance at a time

Runs-upgrade replaces the program file of each app in a list, one instance at a
time, restarts the app and waits for a health gate before it touches the next
one. The first failed gate restores the previous file and ends the rollout, and
every step needs an approval from a person at a terminal.

OxidePM is Linux only. This page uses the `runs-upgrade` adapter (see the
[Runs-upgrade README](../../runs-upgrade/README.md)) with OxidePM 0.5.0 or
later. Import and enable it first with `oxidepm adapter import` and
`oxidepm adapter enable runs-upgrade`. Run every command in the project
directory that holds the spec, the target files and the artifact.

Sample output on this page comes from a run of the container suite. Hashes,
approval IDs and timings differ on every run, and project paths are shown as
`/work/NAME`.

## Set up two instances

Each app has its own target file and opts in with an empty
`[apps.adapters.runs-upgrade]` table. The adapter may only restart apps that
opt in. The workers here are small stand-in scripts that print a version and
wait.

```sh
# example: upgrade-rollout
mkdir -p east west dist
cat > east/worker <<'EOF'
#!/bin/sh
echo "worker v1"
exec sleep 3600
EOF
cp east/worker west/worker
cat > dist/worker <<'EOF'
#!/bin/sh
echo "worker v2"
exec sleep 3600
EOF
chmod +x east/worker west/worker dist/worker
```

```toml
# example: upgrade-rollout
# file: apps.toml
[[apps]]
name = "worker-east"
binary = "./east/worker"
cwd = "."
[apps.adapters.runs-upgrade]

[[apps]]
name = "worker-west"
binary = "./west/worker"
cwd = "."
[apps.adapters.runs-upgrade]
```

```sh
# example: upgrade-rollout
# expect: exit 0, text Started 2 apps
oxidepm start apps.toml
```

```text
✓ Started worker-east (id: 5)
✓ Started worker-west (id: 6)

Started 2 apps
```

## Write the upgrade spec

List the instances in rollout order. `new_sha256` is the digest of the new
file, so compute it when you write the spec. `gate_secs` is how long one
instance has to pass its gate (5 to 600, default 60) and `stable_secs` is how
long the app must stay running with the same restart count (1 to 120, default
10). The values here are short so the example finishes quickly.

```sh
# example: upgrade-rollout
cat > upgrade.toml <<EOF
name = "workers"
new_sha256 = "$(sha256sum dist/worker | cut -d' ' -f1)"
gate_secs = 30
stable_secs = 3

[[instances]]
app = "worker-east"
target = "east/worker"
artifact = "dist/worker"

[[instances]]
app = "worker-west"
target = "west/worker"
artifact = "dist/worker"
EOF
```

With no health check configured for an app, the gate checks only the process
state and the restart count. The plan and the journal call this
`gate: process-only`.

## Preview, request, approve and apply

With no flag, `rolling` prints the plan and changes nothing. The preflight
checks each artifact against `new_sha256` and reads the current digest of each
target.

```sh
# example: upgrade-rollout
# expect: exit 0, text Plan only
oxidepm runs-upgrade rolling upgrade.toml
```

```text
upgrade workers to ebbb9ea8 (2 instances)
Plan only. Gate timeout 30s. Stability window 3s. Stops at the first failure.
worker-east: replace "/work/upgrade-rollout/east/worker" from "/work/upgrade-rollout/dist/worker" (old SHA-256 9f800f6361e2052f4635b1f61064287038ef9a0a10bd822660047bed6c89f590, gate: process-only)
worker-west: replace "/work/upgrade-rollout/west/worker" from "/work/upgrade-rollout/dist/worker" (old SHA-256 9f800f6361e2052f4635b1f61064287038ef9a0a10bd822660047bed6c89f590, gate: process-only)
Plan digest: 83705a40824176d66b1e9e3ef461e8c1aa971039a9307dddd5bb85599baaf3fd
```

Ask for an approval. The request prints an ID. Use it in the next two commands.
The daemon allows five requests that change something per minute, with a burst of
ten, for each adapter. If the request ends with `E_RATE_LIMITED`, no approval was
created: wait a minute and run the same command again. The adapter retries a
rate-limited restart by itself during a rollout.

```sh
# example: upgrade-rollout
# expect: exit 0, text Approval ID
oxidepm runs-upgrade rolling upgrade.toml --request
```

```text
upgrade workers to ebbb9ea8 (2 instances)
Plan only. Gate timeout 30s. Stability window 3s. Stops at the first failure.
worker-east: replace "/work/upgrade-rollout/east/worker" from "/work/upgrade-rollout/dist/worker" (old SHA-256 9f800f6361e2052f4635b1f61064287038ef9a0a10bd822660047bed6c89f590, gate: process-only)
worker-west: replace "/work/upgrade-rollout/west/worker" from "/work/upgrade-rollout/dist/worker" (old SHA-256 9f800f6361e2052f4635b1f61064287038ef9a0a10bd822660047bed6c89f590, gate: process-only)
Plan digest: 83705a40824176d66b1e9e3ef461e8c1aa971039a9307dddd5bb85599baaf3fd
Approval ID: apr_a9ac6c5263fd41d16ee3511f956c790d
oxidepm approvals approve apr_a9ac6c5263fd41d16ee3511f956c790d
```

Approve in a terminal. Piped input cannot confirm an approval. The approval
binds the upgrade name, the new digest, the app names in order, the resolved
target paths with their current digests and both gate times.

```sh
# example: upgrade-rollout
# expect: exit 0, text approved
oxidepm approvals approve APPROVAL_ID
```

```text
Approval:    apr_a9ac6c5263fd41d16ee3511f956c790d
State:       pending
Requester:   adapter:runs-upgrade (via adapter)
Kind:        runs.upgrade
Subject:     upgrade workers to ebbb9ea8 (2 instances)
SHA-256:     83705a40824176d66b1e9e3ef461e8c1aa971039a9307dddd5bb85599baaf3fd
Purpose:     Approve the rolling replacement of the listed files and restart of the opted-in apps.
Created:     2026-12-06T05:13:00.572164276Z
Expires:     2026-12-06T05:23:00.572164276Z

Type 'approve' to confirm: approve
apr_a9ac6c5263fd41d16ee3511f956c790d approved
```

Apply the approved plan from the same directory. The adapter rebuilds the plan
and claims the single-use approval before it changes a file. For each instance
it stages and verifies the new file next to the old one, saves the old file as
`target.prev-NAME`, installs the new file and asks OxidePM to restart the app.

```sh
# example: upgrade-rollout
# expect: exit 0, verdict ALL UPGRADED
oxidepm runs-upgrade rolling upgrade.toml --approval APPROVAL_ID
```

```text
ALL UPGRADED
worker-east: upgraded (9f800f63 -> ebbb9ea8, app running)
worker-west: upgraded (9f800f63 -> ebbb9ea8, app running)
Journal: /home/user/.oxidepm/adapters/state/runs-upgrade/runs-upgrade/workers/journal.jsonl
worker-east: keep the previous file until you no longer need it, then run rm -- '/work/upgrade-rollout/east/worker.prev-workers'
worker-west: keep the previous file until you no longer need it, then run rm -- '/work/upgrade-rollout/west/worker.prev-workers'
```

The previous file of each upgraded instance stays on disk. The result prints the
`rm` command for when you no longer need it.

Read the result of a rollout by name from any directory. The exit code is 0
when every instance upgraded, 1 for a partial or failed rollout, and 2 for
incorrect usage.

```sh
# example: upgrade-rollout
# expect: exit 0, verdict ALL UPGRADED
oxidepm runs-upgrade status workers
```

```text
ALL UPGRADED
worker-east: upgraded (9f800f63 -> ebbb9ea8, app running)
worker-west: upgraded (9f800f63 -> ebbb9ea8, app running)
Journal: /home/user/.oxidepm/adapters/state/runs-upgrade/runs-upgrade/workers/journal.jsonl
```

## What a failed gate does

Now roll out a build that exits as soon as it starts. The new spec has a new
name, because an upgrade name identifies one rollout.

```sh
# example: upgrade-rollout
cat > dist/worker-broken <<'EOF'
#!/bin/sh
echo "worker v3 cannot start"
exit 7
EOF
chmod +x dist/worker-broken
cat > upgrade-broken.toml <<EOF
name = "workers-broken"
new_sha256 = "$(sha256sum dist/worker-broken | cut -d' ' -f1)"
gate_secs = 30
stable_secs = 3

[[instances]]
app = "worker-east"
target = "east/worker"
artifact = "dist/worker-broken"

[[instances]]
app = "worker-west"
target = "west/worker"
artifact = "dist/worker-broken"
EOF
```

```sh
# example: upgrade-rollout
# expect: exit 0, text Approval ID
oxidepm runs-upgrade rolling upgrade-broken.toml --request
```

```text
upgrade workers-broken to eabe61fe (2 instances)
Plan only. Gate timeout 30s. Stability window 3s. Stops at the first failure.
worker-east: replace "/work/upgrade-rollout/east/worker" from "/work/upgrade-rollout/dist/worker-broken" (old SHA-256 ebbb9ea8fa01ecb396d8b9e24bed64bc4598e65ee31791ed3e5797e2a928d579, gate: process-only)
worker-west: replace "/work/upgrade-rollout/west/worker" from "/work/upgrade-rollout/dist/worker-broken" (old SHA-256 ebbb9ea8fa01ecb396d8b9e24bed64bc4598e65ee31791ed3e5797e2a928d579, gate: process-only)
Plan digest: 81f7fe3d4d266a61a9e3291b10e3df47c216ee27f3d6d293a2a89bef343e315c
Approval ID: apr_88105fa218fb52f7718108dad90636a8
oxidepm approvals approve apr_88105fa218fb52f7718108dad90636a8
```

```sh
# example: upgrade-rollout
# expect: exit 0, text approved
oxidepm approvals approve APPROVAL_ID
```

```text
Approval:    apr_88105fa218fb52f7718108dad90636a8
State:       pending
Requester:   adapter:runs-upgrade (via adapter)
Kind:        runs.upgrade
Subject:     upgrade workers-broken to eabe61fe (2 instances)
SHA-256:     81f7fe3d4d266a61a9e3291b10e3df47c216ee27f3d6d293a2a89bef343e315c
Purpose:     Approve the rolling replacement of the listed files and restart of the opted-in apps.
Created:     2026-12-06T05:13:21.991916673Z
Expires:     2026-12-06T05:23:21.991916673Z

Type 'approve' to confirm: approve
apr_88105fa218fb52f7718108dad90636a8 approved
```

The first failed gate ends the rollout. The adapter restores the previous file
of that instance, restarts the app and checks it again. Instances that already
passed keep their new version, and the later targets are left untouched. The
exit code is 1.

```sh
# example: upgrade-rollout
# expect: exit 1, text PARTIAL: 0 upgraded, 1 rolled back, 1 untouched
oxidepm runs-upgrade rolling upgrade-broken.toml --approval APPROVAL_ID
```

```text
Waiting for the rolling upgrade operation
PARTIAL: 0 upgraded, 1 rolled back, 1 untouched
worker-east: rolled_back (ebbb9ea8 -> eabe61fe, app running)
worker-west: untouched (ebbb9ea8 -> eabe61fe, app running)
Journal: /home/user/.oxidepm/adapters/state/runs-upgrade/runs-upgrade/workers-broken/journal.jsonl
worker-east: app is backoff
```

## Resume an interrupted rollout

A stop signal lets a rename in progress finish and records the interruption. If
the adapter is killed, an unfinished rollout refuses another `rolling` command
with the same name. Request a fresh approval with `resume`, approve it and
apply it, using the original spec from the same directory.

```sh
# not run: needs a rollout whose adapter was killed; the rolling-upgrade scenario of the container suite covers the rollout and the rollback but not an interrupted rollout
oxidepm runs-upgrade resume upgrade.toml --request
oxidepm approvals approve APPROVAL_ID
oxidepm runs-upgrade resume upgrade.toml --approval APPROVAL_ID
```

When `status` shows `failed`, inspect the named target, previous file and staged
file and compare their full digests with the plan and the journal before you
restart the app. The
[Runs-upgrade README](../../runs-upgrade/README.md) describes the recovery.

## What is proven

- Rolling upgrade with approval, the health gate and rollback to the previous
  file: `container-tested` on x86_64 with fixture apps (the rolling-upgrade
  scenario of the container suite and the examples on this page), and
  `integration-tested` in the workspace tests.
- Resume of an interrupted rollout: `integration-tested` only.
- On a real service: `owner-seen` still to do. The upgrade has not been run on
  a production service.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Run a soak with caps and resume](run-a-soak-with-caps-and-resume.md) to
watch the upgraded apps afterwards.
