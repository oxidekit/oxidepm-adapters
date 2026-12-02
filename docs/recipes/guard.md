# Keep a shared build machine healthy

Guard is an OxidePM service adapter for Linux. It watches resource pressure,
limits the builds that ask for a slot, and can hold future starts for tagged
apps. These rules coordinate cooperating jobs. Enforce isolation with OS
permissions and resource limits.

Guard fails open when it is unavailable. The build wrapper warns and runs the
command by default, and OxidePM continues to honor any holds already recorded
by the daemon until they expire or are cleared. Cleanup requires a person to
review a plan, approve it, and start the job.

## Import Guard and review the grant

Use Bash, `jq`, `tar`, and the `guard-run` wrapper from `guard/tools/` on your
`PATH`. Use an OxidePM daemon at 0.5.0-rc.3 or later with the approval inbox
available. Set `OXIDEPM_HOME` to a fresh directory and start the daemon with
that same setting. Work in a writable directory on your build disk, outside
the daemon's home. Run the blocks in order in one terminal connected to the
daemon's main socket.
Set `GUARD_ARCHIVE` to the absolute path of your locally built Guard archive
and `GUARD_ARCHIVE_SHA256` to the SHA-256 of that build. The archive contains
`manifest.json` and `oxidepm-guard` at its root. The
[adapter README](../../README.md#preview-adapters) describes source builds.

```sh test
state="${OXIDEPM_HOME:?Set OXIDEPM_HOME to the fresh daemon home}/adapters/state/guard"
oxidepm adapter import "$GUARD_ARCHIVE" --sha256 "$GUARD_ARCHIVE_SHA256"
oxidepm adapter info guard
```

Import leaves Guard disabled. Review the permission summary and the grant
fingerprint. The package reads the following paths, subject to ordinary
filesystem permissions.

| Read path | What Guard reads |
| --- | --- |
| `$STATE` | Its private configuration, saved state, and reports |
| `/proc/loadavg` | Machine load averages |
| `/proc/meminfo` | Available RAM, swap capacity, and free swap |
| `/proc/pressure/cpu` | CPU pressure |
| `/proc/pressure/memory` | Memory pressure |
| `/proc/pressure/io` | I/O pressure |
| `/sys/fs/btrfs` | btrfs device and allocation counters |
| `/sys/devices` | Block-device sizes for btrfs space accounting |

The base grant allows writes only to `$STATE`. Guard gets lifecycle events
and can read status and manage launch holds for apps that opt in. It has
neither network nor program-spawn permission. The daemon requires enforcement
of filesystem reads, filesystem writes, network, and spawn restrictions.

## Set floors, slots, and disk policy

This example uses two slot pools. Under pressure the build pool shrinks from
four slots to two and then to zero, while the check pool keeps one slot.
Choose floors for the machine and tune them as you observe its normal load.
A hard disk floor can stop new grants even with a free slot.

The sample puts disposable output and evidence in separate directories. Guard
counts protected content in scan totals but excludes its lane from reclamation
estimates and cleanup. A protected path covers its descendants, and a protected
name matches any path component of that name. The cleanup parent and zero-day
age are for this disposable example. The usual cleanup age is seven days.

```sh test
work=$(mktemp -d "$(pwd -P)/guard-demo.XXXXXXXX")
lanes="$work/lanes"
mkdir -p "$state" "$lanes/demo-old" "$work/evidence"
printf '%s\n' 'disposable output' > "$lanes/demo-old/output.txt"
printf '%s\n' 'keep this record' > "$work/evidence/result.txt"

work_path=$(jq -cn --arg path "$work" '$path')
evidence_path=$(jq -cn --arg path "$work/evidence" '$path')
lane_path=$(jq -cn --arg path "$lanes/demo-old" '$path')
lanes_path=$(jq -cn --arg path "$lanes" '$path')
cat > "$state/config.toml" <<EOF_CONFIG
protected_paths = [$evidence_path]
protected_names = ["evidence"]
sample_interval_seconds = 2
minimum_dwell_seconds = 10
release_spacing_seconds = 10

[floors]
load_1m_max = 64.0
ram_available_min_bytes = 2147483648
swap_used_max_bytes = 34359738368

[floors.disk_free_min_bytes]
build = 1073741824

[mounts]
build = $work_path

[tags]
demo-worker = ["build"]

[slot_rules.build]
min_slots = 0
max_slots = 4
throttle_slots = 2
freeze_slots = 0

[slot_rules.check]
min_slots = 1
max_slots = 2
throttle_slots = 1
freeze_slots = 1

[gate]
lease_seconds = 3600
max_queue_per_project = 8

[retry.build-conflict]
max_attempts = 3
backoff_seconds = 5
backoff_max_seconds = 30
jitter_percent = 10

[ledger]
tick_seconds = 2
rescan_interval_seconds = 10

[ledger.lanes.demo-old]
roots = [$lane_path]

[ledger.clean]
allowed_parents = [$lanes_path]
min_age_days = 0

[usage.writers]
notify_levels = [75, 90]
stop_writers_level = 95
stop_writers_tag = "build"
margin_points = 3
EOF_CONFIG
```

Slot limits recover gradually after pressure eases. The retry policy counts
the first attempt and retries only when the wrapper is given the policy and
a preset that identifies a conflict. Usage meters take percentages from an
operator or a script acting for one. Here a reading at 95% holds future starts
tagged `build` until a reading falls below 92% or the reading goes stale.

After reviewing the displayed grant, accept its exact fingerprint. Wait for
Guard to finish starting before asking it for status.

```sh test
fingerprint=$(oxidepm --json adapter info guard | jq -er '.fingerprint')
oxidepm adapter enable guard --accept "$fingerprint"
for attempt in $(seq 1 30); do
    if oxidepm --json adapter info guard | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 1
done
oxidepm guard status
```

Preview what a reading of 98% would do without recording the reading.

```sh test
oxidepm --dry-run guard usage set writers=98
```

## Ask for a build slot

Use the wrapper at the point where your runner would launch the build. This
example packages a small output file. A weight of one reserves one slot in
the `build` pool. Set the lease to cover the expected runtime. The wrapper
releases the slot when the command exits, and a lost wrapper's lease expires
on its own. A lease expiry leaves the command running.

```sh test
guard-run --project demo --class build --tag build --weight 1 \
    --lease 3600 --max-wait 30 --no-fail-open -- \
    tar -czf "$work/build.tar.gz" -C "$lanes/demo-old" output.txt
oxidepm guard gate
```

This example requires a grant and returns exit code 75 if Guard is
unavailable or the queue wait expires. Without `--no-fail-open` the same
conditions let the command run with a warning. An explicit refusal, such
as an unknown pool, still fails. Guard looks at the tags passed to the
wrapper and schedules jobs that ask for tickets.

## Hold future starts by tag

Hold the `build` tag for 30 minutes during maintenance. The rule delays new
tickets with that tag and future starts for opted-in apps with the same
tag. Use the app's tags or map them by app name in `[tags]`. Apps opt in
with an `[apps.adapters.guard]` table in their app configuration.

```sh test
until=$(date -u -d '+30 minutes' +%Y-%m-%dT%H:%M:%SZ)
oxidepm guard hold add build --reason 'Build disk maintenance' --until "$until"
oxidepm guard hold list
oxidepm --dry-run guard gate acquire --project demo --class build --tag build
oxidepm guard hold lift build
```

Lifting the rule clears Guard's holds for that tag as it reconciles them.
A separate hold set by a person or another adapter stays in force.

## Give one project priority

Yield mode caps each other project's total running ticket weight across
pools for new grants. This example lets the release build go first while each
other project can add work up to a total weight of one. Live leases stay in
place, and machine floors, holds, and mutexes still apply.

```sh test
oxidepm guard yield start release --slots 1 --until done
oxidepm guard yield list
oxidepm guard yield off release
```

With `--until done`, the yield ends after the project has had a ticket and
then has no queued or running tickets for 60 seconds. It also ends if the
project requests no ticket within ten minutes. Use `yield off` to end it
early.

## Read the disk ledger and reclamation report

The base grant does not include the configured lane roots. Configuring
a path cannot grant access to it. Ask Guard for the required paths before
making a local package.

```sh test
oxidepm guard ledger --grant
oxidepm guard ledger clean --grant
```

For scan-only use, add only the listed roots as read paths. To run the cleanup
exercise below, give this local package read and write access to the
disposable `lanes` parent. The write grant permits changes under that parent
at the filesystem level. Use a directory dedicated to disposable build
output. The cleanup policy and approval checks still apply. Replace the
installed package in the walkthrough's fresh daemon. Removing the package
keeps its configuration and state.

```sh test
mkdir "$work/package"
tar -xzf "$GUARD_ARCHIVE" -C "$work/package" manifest.json oxidepm-guard
jq --arg parent "$lanes" '
    .permissions.fs.read += [$parent] |
    .permissions.fs.write += [$parent]
' "$work/package/manifest.json" > "$work/package/manifest.new"
mv "$work/package/manifest.new" "$work/package/manifest.json"
tar -czf "$work/guard-local.tar.gz" -C "$work/package" manifest.json oxidepm-guard
digest=$(sha256sum "$work/guard-local.tar.gz")
oxidepm adapter remove guard
oxidepm adapter import "$work/guard-local.tar.gz" --sha256 "${digest%% *}"
oxidepm adapter info guard
```

Review the added paths and accept the new fingerprint only if they match your
intended grant. Give the ledger time to refresh. This example uses a short
rescan interval so a cached unreachable result is refreshed promptly after
the grant changes. Use a longer interval for large lanes.

```sh test
fingerprint=$(oxidepm --json adapter info guard | jq -er '.fingerprint')
oxidepm adapter enable guard --accept "$fingerprint"
for attempt in $(seq 1 30); do
    if oxidepm --json guard ledger 2>/dev/null |
        jq -e '.result.lanes["demo-old"].figure.reach == "ok"' >/dev/null; then
        break
    fi
    sleep 1
done
oxidepm --json guard ledger | jq -e '.result.lanes["demo-old"].figure | select(.reach == "ok")'
oxidepm guard ledger lane-state demo-old=merged
oxidepm guard ledger --leftovers
```

The report ranks lanes by estimated reclaimable bytes and age. Active,
unknown, protected, and unreachable lanes contribute zero. On btrfs,
`own_bytes` estimates extents used only by the lane and `shared_bytes`
counts shared extents once per lane. On other filesystems Guard treats
allocated bytes as an upper bound. Check the scan accuracy and reach before
depending on the estimate.

## Preview and approve cleanup

Preview without changing any files or saving a plan.

```sh test
oxidepm --dry-run guard ledger clean
```

### Save the plan

Check that the full path points to the disposable output directory you
intend to remove. Keep the plan ID and digest.

```sh test
plan=$(oxidepm --json guard ledger clean --plan |
    jq -e --arg root "$lanes/demo-old" '
        .result | select((.items | length) == 1 and .items[0].path == $root)
    ')
printf '%s\n' "$plan"
plan_id=$(printf '%s\n' "$plan" | jq -er '.plan_id')
plan_digest=$(printf '%s\n' "$plan" | jq -er '.digest')
```

### Request and approve

Verify the digest against the inbox entry and review its details. In your
terminal, type `approve` at the confirmation prompt and press Enter. The
approval expires after ten minutes and can be used once.

```sh test
approval_id=$(oxidepm --json guard ledger clean --request "$plan_id" |
    jq -er '.result.approval_id')
oxidepm approvals show "$approval_id"
oxidepm --json approvals show "$approval_id" |
    jq -e --arg digest "$plan_digest" '
        .state == "pending" and .kind == "guard.cleanup" and .subject_sha256 == $digest
    ' &&
    oxidepm approvals approve "$approval_id"
```

### Apply and inspect the report

Guard checks the approved plan and rechecks paths and protection before
removal. Compare free bytes before and after the job. Shared extents and
concurrent disk activity can make the observed change smaller than the estimate.

```sh test
job_id=$(oxidepm --json guard ledger clean --apply "$plan_id" --approval "$approval_id" |
    jq -er '.result.job_id')
for attempt in $(seq 1 30); do
    if oxidepm --json guard ledger clean --status "$job_id" |
        jq -e '.result.state == "completed"' >/dev/null; then
        break
    fi
    sleep 1
done
oxidepm --json guard ledger clean --status "$job_id" |
    jq -e '.result | select(.state == "completed" and .report.items[0].outcome == "removed")'
test ! -e "$lanes/demo-old"
test -f "$work/evidence/result.txt"
```

## Check btrfs space

On a build disk with btrfs, configure the mount alias in `[mounts]` and a
matching `[space.NAME]` table with the mount alias and filesystem UUID.
For the `build` mount in this recipe, add this table with your own UUID
and reload Guard.

```toml
[space.build]
mount = "build"
uuid = "00000000-0000-4000-8000-000000000001"
unallocated_min_bytes = 5368709120
metadata_used_max_percent = 80
```

See the [btrfs configuration reference](../../guard/README.md#btrfs-how-much-space-is-really-left).
Once configured, read Guard's view and compare it with the filesystem
counters. The second command was run with filesystem inspection privileges
inside the proof container.

```sh
oxidepm guard space
btrfs filesystem usage -b "$work"
```

The privileged proof run recorded the following excerpt from
`btrfs filesystem usage -b`. Guard matched the byte counters and flagged the
unallocated space below the fixture's 64 MiB floor.

```text
Device size:          268435456
Device allocated:     226492416
Device unallocated:    41943040
```

Compare `df` free space with unallocated device bytes and metadata headroom.
Free data bytes inside allocated chunks are already assigned to data.
Guard can print a balance suggestion for an operator to consider. Running
the report leaves the filesystem unchanged. The proof suite skipped the
sudoers scenario. See the [Guard container proof](../../guard/docs/proof/guard-proof.md).

## Let agents read status

With read access to `status.v1.json`, an agent can display Guard state without
calling an operator verb. Use schema version 1 and check freshness before
displaying a result. Missing, unreadable, stale, or unsupported status means
the current state is unknown. Ignore unknown fields and allow optional
sections to be absent.

```sh test
status_file="$state/status.v1.json"
if snapshot=$(cat "$status_file") &&
    stamp=$(printf '%s\n' "$snapshot" | jq -er 'select(.schema_version == 1) | .written_at') &&
    written=$(date -d "$stamp" +%s) &&
    now=$(date +%s) &&
    view=$(printf '%s\n' "$snapshot" | jq -e --argjson age "$((now - written))" '
        .interval_seconds as $interval
        | select($age >= -$interval and $age <= (.max_age_seconds // ($interval * 3)))
        | {state, build_slots_free: .slots.build.free}
    '); then
    printf '%s\n' "$view"
else
    printf '%s\n' 'Guard status is unavailable' >&2
    false
fi
```

Free slots are advisory. A fresh snapshot cannot grant a ticket or override
a hold. See the [status schema](../../guard/schema/status.v1.json) for fields
including queued tickets, yields, and ledger figures.

## Know where Guard's rules apply

A first start can proceed if an app is registered and launched in one
command before Guard sees it. Register and opt in ahead of time for future
starts. Guard keeps running processes in place when a floor, hold, or yield
changes. Usage readings are separate meters. Guard neither mixes accounts
nor routes work among them. Disk sampling and reporting never delete files.

Keep automation away from the daemon's operator identity. A process running
under the same UID as the daemon can act as the operator. Run untrusted
automation under a separate UID and restrict it to the agent socket where
needed. Grant read access only to the status information it needs.
