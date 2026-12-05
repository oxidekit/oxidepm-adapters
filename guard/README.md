# Guard

Guard is a Linux service adapter that monitors machine resources, applies
launch holds by tag, and schedules builds that ask for a turn.

Use `oxidepm guard help` to list commands. For integrations, see
[Guard status JSON](#guard-status-json).

## Commands

Prefix each usage line with `oxidepm guard`. Put the global `--dry-run` flag
before `guard`. A successful preview returns `0`, including a preview of
an acquire that would queue. Usage errors and Guard refusals return `2`.

| Usage | With `--dry-run` | Exit codes |
| --- | --- | --- |
| `help` | Shows usage | 0, 2 |
| `status [--json]` | Shows status | 0, 2 |
| `explain [--app NAME \| --ticket ID \| --tag TAG]` | Shows reasons | 0, 2 |
| `explain help` | Shows selector usage | 0, 2 |
| `gate [--json]` | Shows pool limits | 0, 2 |
| `gate help` | Shows ticket command usage | 0, 2 |
| `gate acquire --project P --class C [--weight N] [--tag T]… [--lane L] [--label TEXT] [--log PATH] [--lease SECONDS] [--retry NAME] [--mutex KEY]` | Previews a grant or queue position | 0 granted, 10 queued, 2 |
| `gate release ID [--exit CODE [--conflict [--next-log PATH]]]` | Previews release, withdrawal, or retry | 0, 2 |
| `gate renew ID --lease SECONDS` | Previews lease extension | 0, 2 |
| `gate cancel ID` | Previews withdrawal | 0, 2 |
| `gate queue [--json]` | Lists tickets and simulates the next scheduler tick | 0, 2 |
| `hold add TAG --reason REASON --until RFC3339` | Previews adding a rule | 0, 2 |
| `hold list` | Lists active rules | 0, 2 |
| `hold lift TAG` | Counts matching rules without lifting them | 0, 2 |
| `ledger [--lane NAME] [--json]` | Shows scan results | 0, 2 |
| `ledger --grant` | Lists paths for the read grant | 0, 2 |
| [Ledger reclaim report command](#ledger-reclaim-report) | Estimates reclaimable space | 0, 2 |
| `ledger lane-state NAME=STATE [NAME=STATE…]` | Previews updates | 0, 2 |
| `ledger lane-state --list` | Lists saved states | 0, 2 |
| `ledger protect-check PATH` | Checks configured protection | 0, 2 |
| `ledger --forecast [--json]` | Shows disk forecasts | 0, 2 |
| `ledger clean [--plan] [--json]` | Builds a plan without saving it | 0, 2 |
| `ledger clean --request PLANID` | Shows the plan without requesting approval | 0, 2 |
| `ledger clean --apply PLANID --approval ID` | Shows the plan without starting a job | 0, 2 |
| `ledger clean --status [JOBID]` | Shows recorded job status | 0, 2 |
| `ledger clean --grant` | Lists paths for the write grant | 0, 2 |
| `ledger help` or `ledger clean help` | Shows usage | 0, 2 |
| `space [--json]` | Reads btrfs usage | 0, 2 |
| `space --discover` | Lists btrfs filesystems | 0, 2 |
| `space --sudoers --user NAME` | Prints a candidate sudo rule | 0, 2 |
| `space --chunks [--json]` | Shows recent btrfs helper output | 0 |
| `yield start PROJECT --slots N [--until done\|RFC3339]` | Previews a yield | 0, 2 |
| `yield off [PROJECT]` | Previews ending matching yields | 0, 2 |
| `yield list [--json]` | Lists active yields | 0, 2 |
| `yield help` | Shows yield command usage | 0, 2 |
| `usage set LABEL=PERCENT [LABEL=PERCENT …]` | Previews readings, crossings, and hold changes | 0, 2 |
| `usage show [--json]` | Shows meter readings and levels | 0, 2 |
| `override request --minutes N --reason TEXT` | Checks input without requesting approval | 0, 2 |
| `override apply ID` | Checks approval ID syntax without applying the override | 0, 2 |
| `override list [--json]` | Shows the active override | 0, 2 |
| `override cancel` | Previews cancellation | 0, 2 |
| `override help` | Shows override command usage | 0, 2 |

`explain` without a selector lists resource reasons, forecasts, and holds.
Use `--app NAME` for an app's launch hold or wait, `--ticket ID` for a gate
ticket, or `--tag TAG` for active rules on an exact tag. A queued ticket
shows its current blocker, its position in arrival order, and how much
capacity is free in its pool. Clearing the reported blocker makes Guard
recheck the ticket against the other admission rules.

## Configuration

Write `config.toml` in `$OXIDEPM_HOME/adapters/state/guard/` before enabling Guard.
The service reads it on startup. A missing or empty file uses defaults. An
invalid file prevents startup and a named error is written to the adapter's
stderr log at `$OXIDEPM_HOME/adapter-logs/guard/stderr.log`.

```toml
protected_paths = ["/srv/build/evidence"]
protected_names = ["evidence", "corpus"]
sample_interval_seconds = 10
hold_sync_interval_ms = 500
minimum_dwell_seconds = 30
release_spacing_seconds = 30

[floors]
load_1m_max = 8.0
ram_available_min_bytes = 2147483648
swap_used_max_bytes = 1073741824

[floors.disk_free_min_bytes]
scratch = 10737418240

[mounts]
scratch = "/srv/build"

[tags]
builder = ["build", "agent:build"]

[slot_rules.build]
min_slots = 0
max_slots = 4
throttle_slots = 2
freeze_slots = 0
```

| Key | Accepted values | Default |
| --- | --- | --- |
| `sample_interval_seconds` | Positive integer seconds | 10 |
| `hold_sync_interval_ms` | Positive integer milliseconds between hold checks | 500 |
| `minimum_dwell_seconds` | Positive integer seconds | 30 |
| `release_spacing_seconds` | Positive integer seconds | 30 |
| `floors.load_1m_max` | Finite positive one-minute load threshold | Unset |
| `floors.ram_available_min_bytes` | Positive integer byte count | Unset |
| `floors.swap_used_max_bytes` | Nonnegative integer byte count | Unset |
| `floors.disk_free_min_bytes` | Mount names mapped to positive integer byte counts | Empty |
| `floors.thresholds` | Metric names mapped to explicit enter and exit thresholds | Empty |
| `mounts` | Mount names mapped to absolute paths | Empty |
| `tags` | OxidePM app names mapped to lists of distinct Guard tags | Empty |
| `slot_rules` | Named pools with bounds, optional state limits, and optional metric rules | Empty |
| `protected_paths` | List of absolute literal paths | Empty |
| `protected_names` | List of literal entry names | Empty |
| `ledger.lanes` | Lane names mapped to `roots`, lists of absolute directories | Empty |
| `ledger.tick_seconds` | Positive integer seconds between scan slices | 5 |
| `ledger.max_entries_per_tick` | Positive integer operation budget per slice | 500 |
| `ledger.max_millis_per_tick` | Positive integer time limit per slice | 200 |
| `ledger.rescan_interval_seconds` | Positive integer seconds between passes over a lane | 3600 |
| `ledger.orphans.parents` | Absolute parent directories to look for unassigned lane roots | Empty |
| `ledger.leftovers.min_age_days` | Minimum age in whole days for finished and orphan lanes | 7 |

Mount names, pool names, and tag segments use 1 to 64 ASCII letters, digits,
underscores, or hyphens and cannot begin with a hyphen. Colons may separate
segments within a Guard tag of up to 64 bytes. Paths may not contain `..`
components or control characters. Paths are validated as text at startup.

Unknown keys and invalid values prevent startup.

Guard may write only its own state directory. It may read that directory and
five machine files: `/proc/loadavg`, `/proc/meminfo`, `/proc/pressure/cpu`,
`/proc/pressure/memory`, and `/proc/pressure/io`. Configured paths are
declarations and do not widen this grant. Disk ledger roots need their own
read entries, described under Disk ledger.
Mount space is sampled using `statfs` with ordinary path traversal permissions.

### Gate settings

Use the `[gate]` table to configure the queue engine. Each value is a positive
integer. The lease is limited to 86,400 seconds. The log size accepts any
positive TOML integer. The remaining settings accept values up to 4,294,967,295.

| Key | Meaning | Default |
| --- | --- | --- |
| `lease_seconds` | Time a granted ticket can hold slots | 7,200 seconds |
| `aging_seconds_per_slot` | Wait time that offsets one slot a project already holds | 60 seconds |
| `starvation_seconds` | Wait time after which a ticket can reserve its pool | 900 seconds |
| `max_queue` | Maximum waiting tickets across all projects | 256 |
| `max_queue_per_project` | Maximum waiting tickets for one project | 64 |
| `job_log_bytes` | Size limit before job log rotation | 8 MiB |
| `tick_ms` | Interval between queue checks | 1,000 milliseconds |

## Disk ledger

The ledger reports how many bytes each lane's directories use, for example a
worktree, its build directory, evidence and logs. It only reads. It never
changes or removes anything.

```toml
[ledger]
tick_seconds = 5
max_entries_per_tick = 500
max_millis_per_tick = 200
rescan_interval_seconds = 3600

[ledger.lanes.lane-a]
roots = ["/srv/lanes/lane-a/work", "/srv/lanes/lane-a/target"]
```

Lane names follow the mount name rules. Roots are absolute paths without `..`.
No root may equal or contain another root, which would count files twice. At
most 26 distinct roots and orphan parents fit in the read grant.

### How it scans

One dedicated thread scans, at the lowest CPU priority and the idle disk class.
Each tick advances one lane by a slice and then the next tick moves to the next
lane. A slice stops after `max_entries_per_tick` operations or
`max_millis_per_tick` milliseconds, whichever comes first. An operation is one
directory entry, one file open or one extent read, so the budget bounds the work
per tick regardless of tree size. Large trees finish over many ticks. A finished
pass is kept in `ledger.json` next to `state.json` and used again after a
restart. The next pass for a lane starts after `rescan_interval_seconds`.
Unreadable cache files are ignored and rebuilt. The ledger does not use cgroups.

The scan opens directories relative to the root with the kernel refusing symbolic
links, mount crossings and escapes. It does not follow symbolic links, counts
hard-linked files once, and does not enter directories on another device,
including nested btrfs subvolumes. A root that is itself a symbolic link is
refused.

### Figures

`oxidepm guard ledger --json` returns, for each lane, the roots, whether a scan is
running, and the last completed figure:

| Field | Meaning |
| --- | --- |
| `apparent_bytes` | Sum of file sizes |
| `allocated_bytes` | Sum of allocated blocks. Reflinked data counts in every file |
| `own_bytes` | btrfs only. Bytes in extents only this lane uses |
| `shared_bytes` | btrfs only. Bytes in extents also used elsewhere, each counted once |
| `accuracy` | `exact` or `upper_bound` |
| `reach` | `ok`, `partial` when a root could not be opened, or `unreachable` |
| `notes` | Plain reasons for a bound, skipped directories and unreadable entries |
| `newest_modified` | Latest modification time among the roots and entries seen |
| `protected_hits` | First 64 protected entries, relative to their own roots. A dot denotes a root itself |

On btrfs the ledger reads each file's extent map, which needs only read access, and
splits bytes by the shared flag. Shared extents are counted once per lane by
physical address. Compressed extents are counted at their uncompressed size and
mark the figure `upper_bound`. On any other file system `own_bytes` and
`shared_bytes` are absent and `allocated_bytes` is marked `upper_bound`. A lane
whose roots span file systems is also an upper bound. Entries that could not be
read are not counted and are noted.

### Granting access to lane roots

The default grant contains no lane roots or orphan parents. Configuration cannot widen it. A
configured root outside the grant is reported as `unreachable` with a note.
Lane roots are specific to a machine, so granting them is a separate, explicit
step.

1. Write the lanes in `config.toml` and run `oxidepm guard ledger --grant`. It
   prints the absolute path of each configured root and orphan parent.
2. Make a local copy of the adapter package with those paths added to
   `permissions.fs.read` in its manifest, and import it with the archive's
   sha256: `oxidepm adapter import PACKAGE --sha256 HASH`. Use dedicated
   directories outside the OxidePM home, not a parent such as the whole home
   directory or `/`.
3. The new manifest has a new fingerprint. Review it with
   `oxidepm adapter info guard` and enable with that fingerprint. The grant
   gives read access to exactly the listed directories and nothing more.
   Changing the roots later means repeating these steps.

Each added path lets Guard read file names, sizes, and extent maps below that
directory. It cannot write there, change anything there, or reach other paths.
The official package keeps the unchanged grant.

### Protected paths

Set `protected_paths` and `protected_names` at the top level of `config.toml`.
A protected path covers itself and everything beneath it. Use absolute paths
without `..`. Guard records the configured path and its resolved location at
startup. It also matches existing protected directories by device and inode,
so another path to the same directory is covered.

A protected name is one literal path component such as `evidence` or `corpus`.
It protects any entry with that name at any depth and everything beneath it.
The scan still counts protected files in the disk figures. A single hit
excludes the entire lane from reclaimable space. Put evidence in its own lane
if you want the report to estimate space separately for build outputs.

Run `oxidepm guard ledger protect-check /srv/build/evidence/result` to see
whether a path matches and why. The check resolves parent directories and
examines a final symlink as an entry in its own right.

<a id="ledger-reclaim-report"></a>

### Leftovers report

Run `oxidepm guard ledger --leftovers` to see disk use, state, age, and
estimated reclaimable space by lane. With `--json`, the rows are in
`result.rows`. Rows are ordered by reclaimable bytes, then age, both highest
first, with the lane name breaking ties. The report reads scan results and
deletes nothing.

Record lane state with `oxidepm guard ledger lane-state lane-a=finished lane-b=merged`.
A person can set `active`, `finished`, `merged`, or `superseded` for one or
more lanes in the same call. Use `lane-state --list` to see saved states and
update times. Put `--dry-run` before `guard` to preview an update without
saving it. A lane with no state record is `unknown`.

```toml
[ledger.orphans]
parents = ["/srv/build/unassigned"]

[ledger.leftovers]
min_age_days = 7
```

Each immediate child directory outside the configured lane roots becomes an
`orphan:CHILD` lane. If multiple children have the same name, the report adds
a numbered suffix to distinguish them. Guard looks for these directories when
it starts and again at the scan interval. Add the parent to the read grant.

Merged and superseded lanes can contribute to the estimate immediately.
Finished and orphan lanes must reach the minimum age, measured from the newest
modification seen during the scan. The estimate uses own bytes when available
and allocated bytes otherwise. Protected, active, unknown, unreachable, and
still-scanning lanes contribute zero. An orphan that contains a configured
lane also contributes zero.

### Cleanup safety

Choose dedicated build directories for cleanup in `config.toml`.

```toml
[ledger.clean]
allowed_parents = ["/srv/build/lanes"]
min_age_days = 7
allowed_states = ["merged", "superseded"]
```

Each planned lane must have a single root directly below an allowed parent.
Parents must be absolute paths at least three components deep. Use dedicated
directories outside the OxidePM home and your login home. Cleanup defaults to
merged and superseded lanes that are at least seven days old.

A person runs each cleanup stage as a separate Guard command.

1. Run `oxidepm guard ledger clean` to save a dry-run plan. It prints the
   path of each item, the estimated byte total, the plan ID, and its SHA-256
   digest. Guard retains the five newest plans. Add `--json` for structured
   output.
2. Run `oxidepm guard ledger clean --request PLANID` to request a ten-minute
   approval. Read the full path list printed by Guard. Use
   `oxidepm approvals show ID` and compare its digest with the plan digest
   before running `oxidepm approvals approve ID` at the main-socket terminal.
3. Run `oxidepm guard ledger clean --apply PLANID --approval ID`. Guard
   checks the saved plan against its approval and uses that approval once.
   It prints a job ID and runs the cleanup in the background. Run
   `oxidepm guard ledger clean --status JOBID` for progress and the final
   report. Omit the ID to see the latest job. Guard runs one job at a time
   and keeps the five most recent job records.

Put `--dry-run` before `guard` to preview these commands without saving a plan,
posting an approval, or starting a job. Cleanup also stays a dry run when the daemon lacks the approval API or the package
lacks an enforced write grant for a planned parent. The shipped package's
write access is limited to its state directory. Run
`oxidepm guard ledger clean --grant` to print the exact
`permissions.fs.write` list for a local package. Adding those parents lets
Guard remove anything beneath them that a plan names. With the filesystem
sandbox enforced, Guard can write only beneath the listed parents and in its
private state directory. Import and accept the local package fingerprint as
described in [Granting access to lane roots](#granting-access-to-lane-roots).

The OxidePM home, active lanes, protected paths and names, directories
matching a protected device and inode, and nested mounts are kept. Guard
unlinks symlinks as entries and leaves their targets intact. It checks the
whole plan for protected content before removing anything, then rechecks
policy and directory identity during removal. A permission failure stops
further work in that parent.

A failed or interrupted job can leave a partly removed lane. Inspect the
report and item audit before making a fresh plan for another attempt. Jobs are recorded in
`clean-jobs.json` and an interrupted job stays stopped after a restart.
The append-only `clean-audit.jsonl` records each item and its before-and-after
free space, with one previous file retained after rotation at 5 MiB. Shared
btrfs extents and concurrent filesystem activity can make measured reclaim
lower than the plan's estimate.

A process with the daemon's Linux UID can impersonate the operator on the
main socket, so isolate automated clients by UID or give them access only to
the agent socket.

## Floors and hysteresis

Guard samples immediately on startup and then at the configured interval.
It reports `load_1m`, `load_5m`, `load_15m`, `ram_available_bytes`,
`swap_used_bytes`, and `disk_free_bytes.<mount>`. Disk readings report bytes
available to an unprivileged user. Pressure metrics follow the pattern
`psi_<resource>_<kind>_avg10`, with resource `cpu`, `memory`, or `io` and
kind `some` or `full`. PSI values are percentages.

Each configured metric moves between `ok`, `warn`, and `freeze`, one level at
a time. Rising pressure must cross the enter threshold. Recovery meets or
passes the exit threshold. After a transition, a metric stays at the new
level for at least `minimum_dwell_seconds`. The highest metric level sets the
combined state, where `warn` maps to `throttle`. Combined recovery steps down
from `freeze` to `throttle` to `ok`, at least `release_spacing_seconds` after
the previous combined transition.

The existing maximum and minimum settings supply the freeze enter threshold.
Default thresholds are derived as percentages of that limit. Byte thresholds
round down to whole bytes.

| Configured limit | Warn enter | Warn exit | Freeze exit |
| --- | --- | --- | --- |
| Maximum load or swap | 90% | 80% | 95% |
| Minimum RAM or disk space | 110% | 120% | 105% |

To set all four thresholds explicitly, use a metric's status name. For
example, apply a five-minute load floor with this table.

```toml
[floors.thresholds.load_5m]
warn_exit = 5.0
warn_enter = 6.0
freeze_exit = 7.0
freeze_enter = 8.0
```

For load, swap, and pressure, use
`warn_exit < warn_enter <= freeze_exit < freeze_enter`. For RAM and disk,
reverse those comparisons. Byte thresholds are integers, load thresholds
are finite and nonnegative, and PSI thresholds range from 0 to 100. Use
either an explicit table or the maximum or minimum setting for a metric.
Quote a disk metric name in TOML, as in
`[floors.thresholds."disk_free_bytes.scratch"]`. Metrics without thresholds
are reported for observation only.

Each metric reports its `value`, `level`, `availability`, `sampler_stale`, and
`reason`. Missing PSI files or a missing `full` line are `unavailable`.
Read or parse failures retain the last value and level. Three consecutive
misses set `sampler_stale` and the reason reports the value as unknown.
A successful read clears the flag. Failed reads of configured metrics
delay combined recovery.

## Growth forecast

Guard keeps recent free-space readings for each configured mount and
allocated-byte totals from completed scans of each configured ledger lane.
It samples mounts at startup and at the forecast interval. Lane scans
contribute a sample when all roots are readable. Guard writes the history to
an owner-only `series.json` in its state directory after batches of ten new
samples and at shutdown. A damaged history is ignored.

```toml
[forecast]
interval_seconds = 300
window_hours = 24
retain_days = 7

[mounts]
scratch = "/srv/build"

[floors.disk_free_min_bytes]
scratch = 21474836480

[ledger.lanes.release]
roots = ["/srv/build/release"]
mount = "scratch"
```

The example uses the default forecast settings. The sample interval is
1 to 3600 seconds, retention is 1 to 7 days, and the window is at least
one hour and fits within retention. For mounts with floors, Guard takes the
median of the free-space changes in overlapping one-hour windows. A
shrinking trend produces estimated hours to the warning and freeze enter
thresholds. A crossed threshold has zero hours remaining. The estimate is
empty when history is too short or free space is flat or growing. Guard
ranks up to three lanes assigned to that mount by bytes gained in the
window and shows their growth rates in GiB per hour.

Use `oxidepm guard ledger --forecast` for the forecast lines or add
`--json` for the underlying estimates. `oxidepm guard explain` includes
the same lines. `guard status` and `status.v1.json` include a `forecast`
map keyed by mount and a `paused_lanes` map keyed by lane with its queue
reason. Empty maps are omitted from status.

A lane's optional `mount` must name an entry in `[mounts]`. New gate
tickets submitted with `--lane` wait while that mount is in warning
(`disk_soft_floor_MOUNT`) or freeze (`disk_hard_floor_MOUNT`). Guard uses
the metric's existing dwell and exit thresholds when granting tickets
again. Other gate rules still apply. The hard floor also sets
`critical: true` on that mount's disk metric and sends a host audit note
on entry, at most once every 30 seconds per mount. These disk holds affect
gate tickets only. Apps started through OxidePM are unaffected.

## btrfs: how much space is really left

Run `oxidepm guard space --discover` and copy the UUID for the filesystem
you want to monitor. Set its mount path in `[mounts]` and refer to that name
from `[space.NAME]`. A UUID is required for each space check.

```toml
[mounts]
build = "/mnt/build"

[space.build]
mount = "build"
uuid = "00000000-0000-4000-8000-000000000001"
unallocated_min_bytes = 5368709120
metadata_used_max_percent = 80
```

Re-enabling Guard with the btrfs grant requires the owner's consent. Use
the fingerprint from `oxidepm adapter info guard` with
`oxidepm adapter enable guard --accept FINGERPRINT`. The two static read
paths, `/sys/fs/btrfs` and `/sys/devices`, give Guard read-only access to
kernel information in those directory trees, subject to normal Linux file
permissions. The btrfs allocation counters and the block-device size
counters are world-readable. Block-device size lookups resolve under
`/sys/devices`.

`oxidepm guard space` shows the same free bytes an unprivileged `df` sees.
Device size is the sum of block-device sizes. Allocated bytes include
every copy used by the data, metadata, and system profiles. Unallocated
bytes are the device size minus that allocation. Free bytes inside
allocated data chunks are already assigned to data. Metadata has its own
capacity, used percentage, and remaining bytes. The allocation ratio is
the raw allocated bytes divided by the total logical chunk bytes. Device
capacity outside a resized btrfs filesystem can appear in the raw
unallocated count.

The saved example has single data and duplicated metadata and system
profiles.

| Reading | Bytes |
| --- | ---: |
| Free space reported by `df` | 491,021,643,776 |
| Device size | 1,000,204,886,016 |
| Allocated | 649,638,969,344 |
| Unallocated | 350,565,916,672 |
| Data used | 496,280,489,984 |
| Free inside allocated data chunks | 140,456,800,256 |
| Metadata used | 3,189,833,728 |
| Metadata total | 6,442,450,944 |
| Global reserve | 536,870,912 |

The example has 49.51% of allocated metadata in use and an allocation
ratio of about 1.0100.

With one data profile, Guard compares the mount's `statfs` total with
allocated logical data bytes. A difference greater than 1 MiB sets
`uuid_unverified`. The kernel's mount total can include capacity beyond
allocated data chunks, so this flag can appear with a correct UUID.
Guard also sets the flag when it cannot make the comparison. Verify the
UUID before acting on a report with the flag. A non-btrfs mount reports
`not btrfs`. A missing or invalid counter makes the report unavailable.
Mixed data and metadata block groups, parity RAID profiles, and missing
device sizes are unsupported.

Guard samples `btrfs_unallocated_bytes.NAME` and
`btrfs_metadata_used_percent.NAME` each tick with the usual dwell and
release spacing. NAME is the space check's table name. The configured
limits are the freeze entry thresholds. The other thresholds are
percentages of those limits.

| Limit | Default | Warn enter | Warn exit | Freeze exit |
| --- | --- | ---: | ---: | ---: |
| `unallocated_min_bytes` | 5 GiB | 110% | 120% | 105% |
| `metadata_used_max_percent` | 80% | 90% | 80% | 95% |

For example, an 80% freeze entry derives 72% warn entry, 64% warn exit,
and 76% freeze exit. Byte thresholds round down to whole bytes.

When unallocated bytes fall below the configured minimum and more than
10% of allocated data capacity is free, Guard can print
`btrfs balance start -dusage=10 MOUNT` for the operator to consider. The
suggestion is text. Use `oxidepm guard space --json` for the numeric
report. `guard status` and `status.v1.json` include the latest report in a
`space` map keyed by check name when space checks are configured.

### Optional sudo rule

The sudoers candidate grants a named user read-only access as root to
`btrfs filesystem usage -b` and `btrfs device stats` on each configured
btrfs mount. It also grants `compsize -x -b` on configured lane roots
that are on btrfs when the rule is generated. Guard includes mounts named
by `[space.NAME]` and other configured mounts it can identify as btrfs.
Use literal absolute paths with ASCII letters, digits, slashes, periods,
underscores or hyphens. The account name uses lowercase letters, digits,
underscores or hyphens and starts with a letter or underscore.

1. Generate the candidate as the account that runs OxidePM.
   `oxidepm guard space --sudoers --user "$(id -un)" > oxidepm-guard-btrfs`
2. The owner checks each line and verifies the chosen mount and lane paths
   are controlled by the owner, including their parent directories. Run
   `visudo -cf oxidepm-guard-btrfs` to check the syntax.
3. After approving the exact lines, the owner installs the file as
   `/etc/sudoers.d/oxidepm-guard-btrfs`, owned by root with mode `0440`.
   See `sudoers/oxidepm-guard-btrfs.example` for a sample candidate.
4. With jq available and the binaries at `/usr/bin/btrfs` and
   `/usr/bin/compsize`, run
   `./tools/guard-btrfs-chunks --check` as the named user. It checks
   whether sudo lists each exact invocation for that user. Run
   `./tools/guard-btrfs-chunks` as the same user to collect the reports.
   A user timer can run the helper with the same OxidePM environment.

The helper runs outside the sandbox and uses noninteractive sudo. It writes
reports to `$OXIDEPM_HOME/adapters/state/guard/chunks/` by default.
`oxidepm guard space --chunks` shows helper files up to 15 minutes old
and displays up to 64 KiB from each file. With `--json`, the `chunks`
object uses filenames as keys. If the adapter reply cannot hold every report,
the response gives the omitted count and plain text shows the full listing.

The rule is worthless while agents run as the same user or can read the sudo
password. Keep the helper, its environment and the named paths under the
owner's control.

## Slot rules

Each pool has a floor (`min_slots`) and a ceiling (`max_slots`). The ceiling
applies in the `ok` state. In `throttle` and `freeze`, the pool uses
`throttle_slots` and `freeze_slots`, which default to the ceiling and floor
respectively. Slot counts are unsigned 32-bit integers and must satisfy
`min_slots <= freeze_slots <= throttle_slots <= max_slots`.

This configuration defines two pools. Swap pressure can limit the build pool
to one slot independently of the combined guard state.

```toml
[slot_rules.build]
min_slots = 0
max_slots = 4
throttle_slots = 2
freeze_slots = 0

[slot_rules.build.metrics.swap]
metric = "swap_used_bytes"
enter = 805306368
exit = 536870912
slots = 1
recover_after_seconds = 120

[slot_rules.agents]
min_slots = 1
max_slots = 3
throttle_slots = 2
```

A metric rule uses a name from status, even if the metric has no machine
floor. Rule names follow the same rules as pool names. The limit takes effect
when a reading crosses `enter` in the direction of higher pressure. Swap,
load, and PSI cross above the threshold. Available RAM and disk space cross
below it. The `exit` threshold must be on the lower-pressure side of
`enter`. Guard lifts the limit after readings meet or pass `exit` in the
recovery direction for `recover_after_seconds`, which defaults to
`minimum_dwell_seconds`. Missing readings restart this recovery timer.

Guard applies the lowest state or active metric limit in each pool. Counts
drop to that limit on the current sample and rise by one at intervals of at
least `release_spacing_seconds`. A missing reading for a pool rule pauses
increases for that pool. Pools with state limits also pause increases when a
configured machine floor misses a reading.

Each count change adds a record with the pool, previous count, new count,
and a reason naming the metric, value, and rule. Guard keeps the latest 64
changes in chronological order in both the state file and `status`.
Guard publishes counts for callers to consume through `gate`.

## Build-gate

Builds that request a ticket share the available slots in their configured
pool. Use the pool name as the class. A job uses one slot by default. Give
heavier jobs a higher `--weight`, up to the pool's configured maximum.
Guard grants eligible requests when their weight fits. It favours projects
using fewer slots and gives longer waits more priority. A machine freeze or
an active hold matching any request tag delays a grant. Running jobs keep
their leases through changes to holds or slot counts.

Use the Bash wrapper from this directory to keep acquisition, waiting, and
release together.

```sh
./tools/guard-run --project my-project --class build --tag build \
  --lease 3600 --max-wait 300 -- cargo build --locked
```

The gate applies to jobs that ask for a ticket. For apps launched through
OxidePM, the daemon enforces the [launch holds](#holds) Guard sets on opted-in
apps.

People can use `oxidepm guard gate help` for the manual commands. Acquire
returns `0` with a granted ticket or `10` with a queued ticket. A refusal
or usage error returns `2`. `gate queue --json` lists waiting and running
tickets. `gate release ID --exit CODE` finishes a lease or withdraws a
request that is still waiting. `gate cancel ID` withdraws a waiting request.
Put `--dry-run` before `guard` to preview an acquire or release.

The wrapper sends one acquire for a job and one release per attempt. While
queued it reads `gate.status.txt` every two seconds, leaving daemon request
capacity available for other commands. The daemon limits caution and
dangerous requests by actor for automated callers. Human calls are exempt.
If acquire returns `E_RATE_LIMITED` or reports that the caller asked too
often, the wrapper waits 15 seconds between retries and tries up to 20 more
times. Automated readers can read `gate.status.txt`. Gate commands require
a human actor.

The wrapper runs the command with a warning if Guard is unavailable. This
includes a missing ticket or a ticket file older than three sample intervals.
`--max-wait` sets a queue wait limit in seconds and uses the same fallback
when it expires. The default is to wait while the file stays fresh and the
ticket stays queued. Use `--no-fail-open` to exit with code `75` instead.
An explicit refusal such as an unknown pool exits with code `2`. The wrapper
forwards SIGINT and SIGTERM to the command and returns its exit code.

Set `--lease` long enough to cover the expected runtime. The lease starts
when Guard grants the ticket. It frees the slots on expiry if the wrapper
cannot release them, including after SIGKILL. Expiry leaves the command
running. A person can extend a live lease with `gate renew ID --lease SECONDS`,
up to 24 hours from the original grant. Guard restores queued tickets and
live leases on restart. It records finished attempts, queue wait, wall time,
exit code, and any supplied log path in `jobs.jsonl`.

### Engine conflicts

Set up a named retry policy in `config.toml`. These are the defaults for a
policy. The attempt limit includes the first run and accepts 2 through 10.
Both delay settings accept positive 32-bit unsigned seconds. Guard doubles
the initial delay after each conflict, caps the base delay at
`backoff_max_seconds`, then varies it up or down by up to `jitter_percent`
(0 through 50). A job keeps the policy it acquired.

```toml
[retry.unreal]
max_attempts = 4
backoff_seconds = 30
backoff_max_seconds = 300
jitter_percent = 20
```

```sh
./tools/guard-run --project my-project --class build --mutex unreal-main \
  --retry unreal --retry-preset presets/unreal-conflict.retry -- ./build.sh
```

The preset is a plain data file. Copy it and edit its `pattern=TEXT` lines
to match literal, case-sensitive substrings or add `exit=N` lines for
specific nonzero exit codes (1 through 255). Lines beginning with `#` are
comments. The Unreal preset contains patterns only. After a nonzero exit,
the wrapper checks for a listed exit code or a pattern in the last 64 KiB
of the attempt's log. With `--log`, give an absolute path to a log the command
appends to or replaces with a new file. Appended logs are checked for new
bytes only, and the job records share the supplied path. Without `--log`,
the wrapper tees stdout and stderr into a
separate file per attempt under `${OXIDEPM_HOME:-$HOME/.oxidepm}/guard-run/`.
Keep or remove those files as needed.

A conflict frees the slot while the next attempt waits with reason
`retry_backoff`. The wrapper waits for another grant and returns the last
command's exit status if the cap is reached or the new grant cannot be
confirmed. For manual use, `gate release ID --exit CODE --conflict` requires
a job with a retry policy and a nonzero exit code. The reply gives the next
ticket ID when the job is queued again. Use `--next-log PATH` to give that
ticket a different log path. The history retains the first ticket ID as
`job_id`, numbers the attempts, and includes all their log paths in the
final `retry_cap` record.

`--mutex KEY` allows one live ticket per key across all pools. Keys use 1–64
ASCII letters, digits, underscores or hyphens and cannot start with a
hyphen. A blocked ticket reports `mutex_KEY_busy`. This is coordination for
jobs that use the gate. Engine mutex isolation through a per-view overlay
belongs to the separate engine-views package.

## Approvals

A person can request and apply a temporary gate freeze override. Use a
duration from 1 to 60 minutes and give a reason the approver can evaluate.

```sh
oxidepm guard override request --minutes 15 --reason "Finish the scheduled build"
oxidepm approvals show <id>
oxidepm approvals approve <id>
oxidepm guard override apply <id>
oxidepm guard override list
oxidepm guard override cancel
```

Guard prints the approval ID and the command to approve it. The approval
expires after 10 minutes. Decide from a terminal connected to the daemon's
main socket as the daemon's Linux user. The approval is bound to this
request and can be used once. Guard requires approval before applying an
override and refuses requests on a daemon without the approval inbox.

The core approval inbox documents the same-UID limit.

> A process running under the daemon's Linux UID can pose as a person on the main socket,
> allocate a pseudoterminal and supply its own input, or modify the local database
> and audit logs.

For isolation, run automated clients under a separate Linux UID or in a
container with access only to the agent socket. That socket cannot decide
approvals. Guard also requires a human actor to request, apply, or cancel an
override.

The duration starts when Guard applies the approved request. Only one
override can be active. Guard restores its remaining time after a restart
and `override cancel` ends it early. Use `override list --json` to read
the active override and its deadline. Guard stores request bindings and the
active override in its private `overrides.json`.

During a combined freeze caused by load, memory, swap, or pressure, the
gate can grant tickets up to each pool's `throttle_slots` count or its
ceiling if `throttle_slots` is unset. Stricter metric slot limits still
apply. A hard disk floor still blocks grants. Disk lane pauses, holds,
project yields, mutexes, and leases continue to apply. Resource status
continues to report the measured freeze. Existing ticket leases continue
when an override ends.

## Yield mode

Give a project priority with `oxidepm guard yield start PROJECT --slots N`.
Each other project can have at most `N` total running ticket weight across
all pools. Use `--slots 0` to hold every new grant for those projects. Guard
keeps live leases and grants eligible priority tickets ahead of ordinary
tickets. Machine limits, holds, and mutex rules still apply. A ticket held by
a yield reports `yield_for_PROJECT`.

```sh
oxidepm guard yield start main-build --slots 1 --until done
oxidepm guard yield list
oxidepm guard yield off main-build
```

A yield lasts four hours by default. Set `--until` to a future RFC 3339
timestamp or to `done`. With `done`, the project must have a ticket and
then spend 60 seconds with no tickets queued or running. If the project
has no ticket in the first 10 minutes, Guard ends the yield and logs the
reason. Every yield ends within 24 hours.

Overlapping yields each end independently. Guard applies the strictest cap
that applies to a project and gives priority to every project with an active
yield. Each yield exempts its own project. Use `yield off PROJECT` to end all
yields for that project or `yield off` to end them all. Guard then applies the
remaining caps and the current pool limits. Only people can use the yield
commands. Put `--dry-run` before `guard` to preview any yield command.

Guard restores active yields from its private `yield.json` after restart
and removes yields that ended while it was stopped. It sets a damaged file
aside as `yield.json.bad` and resumes ordinary admission.

## Holds

`oxidepm guard hold add` creates a rule for an exact tag. Use a short reason
and a future RFC 3339 timestamp. Guard records the person identified by the
daemon and stores the deadline in UTC.

```sh
oxidepm guard hold add agent:build --reason 'Build maintenance' --until 2030-06-01T12:00:00Z
oxidepm guard hold list
oxidepm guard hold lift agent:build
```

`hold lift` removes all active rules for that tag. Add `--dry-run` before
`guard` to preview an addition or lift. When several rules match an app,
Guard uses the one with the latest expiry. The most recently added rule
wins a tie.

Guard matches registered apps by their OxidePM tags and the tags assigned
by app name in Guard's `[tags]` configuration. It checks after lifecycle
events and at the configured interval, at most once every 50 milliseconds.
For clusters, the hold applies to the parent and its instances. Guard sets
daemon holds with the rule's reason and deadlines of at most 24 hours. It
renews them while the rule remains active and clears its own holds when
they are no longer needed. The daemon honours already committed holds
until they are cleared or expire, even if Guard is down. It may take
longer to apply or lift a large batch because the daemon limits the rate
of app hold changes.

The daemon checks committed holds before launching apps. A held start waits
until release or expiry. Holds never stop running processes. If an app is
created and started in one command before Guard sees it, that first start
can proceed. Callers that need a first-start check can consult slot counts
with `oxidepm guard gate` or use a wrapper that checks the intended tags
against `oxidepm guard hold list` before starting the app.

`oxidepm status --json` shows an app's effective `hold_reason` and
`hold_until`. `oxidepm guard status` reports `active_holds`, `app_holds`
keyed by app ID, any `hold_issues`, and `hold_sync_error`. `oxidepm guard
explain` includes the rules, applied holds, and any conflicts. When an app
already has a hold from a person or another adapter, Guard leaves it in
place and reports the conflict. Keep reasons free of secrets.

### Admission consent

Enable Guard with the fingerprint shown by `oxidepm adapter info guard`.
The grant requires OxidePM 0.5.0-rc.3 or later. It grants Guard read access
and the ability to set or clear holds on opted-in, unprotected apps. An app
opts in by declaring `adapters.guard` in its app configuration. The daemon
checks ownership on each hold change and sends Guard lifecycle events for
opted-in apps. The grant gives Guard no authority to start, stop, restart,
or delete apps.

Only people can add or lift Guard hold rules. The daemon refuses AI calls
to adapter verbs when the adapter has admission access. Allowing an AI to
set holds for its own tag requires a future daemon path.

## Usage thresholds

Guard accepts percentages from a person or from a script running as a person.
Guard reads no credentials and makes no vendor calls. It never mixes accounts
and never routes work.

```toml
[usage.writers]
notify_levels = [50, 75, 90]
stop_writers_level = 95.5
stop_writers_tag = "build"
critical_level = 97
margin_points = 3
stale_after_minutes = 30
reset_hour_utc = 0

[usage.checks]
notify_levels = [75, 90]
```

Use a separate label for each meter. Labels have 1 to 64 letters, digits,
underscores, or hyphens and cannot start with a hyphen. Readings and percentage
settings accept 0 through 100 with up to one decimal place. Notification levels
and the stop-writers level are optional. A stop-writers level requires a valid
Guard tag. Critical defaults to 97, the margin to 3 percentage points, and
staleness to 30 minutes.

This feeder takes two percentages from its caller and batches them in one
call. Run it every five minutes with the latest readings.

```sh
#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    printf 'usage: %s WRITERS_PERCENT CHECKS_PERCENT\n' "$0" >&2
    exit 2
fi

# Submit both readings together.
exec oxidepm guard usage set "writers=$1" "checks=$2"
```

Guard stamps each batch when it receives it. A threshold fires on the first
reading at or above it. It re-arms when a reading falls strictly below the
threshold minus the margin. The optional UTC reset hour (0 through 23)
also re-arms thresholds once per day for the next reading. A reset leaves
an active hold in place.

Notification and critical crossings each add an event and send a daemon
audit note. The stop-writers threshold adds a system-owned launch hold for
its tag. A fresh reading at or above the threshold renews that hold for twice
the stale interval. Readings in the margin below the threshold keep the
existing deadline. A reading below the margin lifts the meter's rule. When a
reading becomes stale, Guard records a `meter_stale` event and lifts that
meter's rule. Other rules on the same tag continue to apply. Guard reconciles
automatic rules from the meter readings, so an eligible rule can reappear
after `guard hold lift`.

`oxidepm guard usage show` prints the readings and levels. Add `--json` for
the meter fields keyed by label under `usage.meters` and the last 64 events.
The same data is available as `usage` in
`guard status` and `status.v1.json`. An unfed meter shows `meter_stale` with
no reading. Use `oxidepm --dry-run guard usage set writers=98` to preview
crossings and hold changes.

Guard saves the last readings, threshold state, and events in `usage.json`
in its private state directory. A restart preserves crossings that have
already fired.

## Guard status JSON

The v1 contract covers `oxidepm guard status --json` at `result.public`
and the on-disk snapshot. [Status JSON Schema](schema/status.v1.json)

Guard writes `status.v1.json` and `gate.status.txt` into its state directory,
`${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/guard/`. Periodic publications
are limited to one per second. Changes to tickets publish immediately.
The daemon creates the directory with mode 0700 and Guard writes both files
with mode 0600. Each file is replaced atomically, so readers see complete
snapshots.

```json
{
  "schema_version": 1,
  "written_at": "2030-01-01T00:00:10Z",
  "interval_seconds": 10,
  "max_age_seconds": 30,
  "state": "ok",
  "slots": {"build": {"limit": 4, "in_use": 0, "free": 4, "waiting": 0}},
  "holds": [{"tag": "build", "expires": "2030-01-01T01:00:00Z"}],
  "metrics": {"load_1m": {"value": 1.25, "state": "ok"}},
  "gate": {"queue": [], "running": []},
  "yields": [],
  "usage": {"meters": {}, "events": []},
  "overrides": null
}
```

Without `--json`, `guard status` prints the adapter's full status object.
With `--json`, the CLI places that object under `result`. Use its `public`
field for the v1 contract.

`limit` is the number `oxidepm guard gate --json` reports under
`result.slots`. `in_use` is the total weight of running tickets, `free`
is the remaining capacity, and `waiting` counts queued tickets in the pool.
`gate.queue` lists tickets in arrival order with their project, class, queue
position, reason and time waited. `gate.running` lists each live ticket with
its project, class, weight and lease expiry. `yields` lists active yields
with their project, cap, start time and end condition. `forecast`, `space`,
and `paused_lanes` describe disk estimates, btrfs usage, and floor pauses.
`usage` contains meter readings and recent events. `ledger` is keyed by lane
name and lists allocated bytes, own bytes, scan accuracy, scan time, and
lane state. Scan fields are null before a completed scan, and own bytes
can remain unknown on filesystems that cannot report them. `overrides`
contains the active freeze override's `expires_at` or null. The snapshot
omits job labels, job log paths, app names, and hold and yield owners.

Consumers must ignore unknown fields and handle absent optional sections.
Adding a field keeps `schema_version` at 1. Changing or removing a field
requires `schema_version` 2 and the new file name `status.v2.json`.

`gate.status.txt` has one space-delimited line per active ticket. A queued
ticket has `state=queued`, a one-based position, and `lease_expires=-`. A
running ticket has `state=running`, `position=0`, `reason=-`, and an RFC
3339 lease deadline. For example, a queued line reads as follows.

```text
ticket=t00000000000000000001-1234abcd state=queued position=1 pool=build reason=waiting_for_slots lease_expires=-
```

Use `--state-dir` to point the wrapper at a different directory containing
these files.

A snapshot is fresh through `written_at + max_age_seconds`. Guard sets
`max_age_seconds` to three times `interval_seconds`. Use that same fallback
for older files without the field. Guard stops rewriting the file when
sampling stops. Treat stale, missing, unreadable, and unsupported snapshots
as unknown. For advisory displays, show that Guard status is unavailable.
If a caller's policy allows fail-open, proceed with a warning when the
snapshot is unknown. An explicit hold or queue decision comes from the
daemon.

The Rust helper `oxidepm_adapter_guard::publish::read` returns `Fresh`,
`Stale`, `Missing`, or `Invalid`. It also rejects a timestamp more than one
sample interval ahead of the reader's clock.

```sh
f="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/guard/status.v1.json"
stamp=$(jq -er 'select(.schema_version == 1) | .written_at' "$f") || exit 1
written=$(date -d "$stamp" +%s) || exit 1
age=$(( $(date +%s) - written ))
interval=$(jq -er '.interval_seconds' "$f") || exit 1
max_age=$(jq -er '.max_age_seconds // (.interval_seconds * 3)' "$f") || exit 1
[ "$age" -ge "$((-interval))" ] && [ "$age" -le "$max_age" ] ||
    { echo "Guard status is unavailable" >&2; exit 1; }
jq -r '.slots.build.free' "$f"
```

## State

Guard creates `state.json` alongside `config.toml` with owner-only permissions.
Version 2 stores the last combined state, metric readings and levels, miss
counts, slot counts, and change history. It also stores active hold rules,
the last 64 expired rules, and the app holds Guard tracks across restarts.
Earlier version 2 files may omit slot and hold data. Guard upgrades version
1 state files on the next save. Guard restores saved levels and slot counts
on startup, applies the configured bounds, and starts fresh dwell and
release timers.
Guard syncs a temporary file in the same directory, renames it over the
destination, and syncs the directory. Startup reads the committed file.
Invalid state or an unsupported schema version prevents startup and leaves
the file intact.
