# Guard

Guard is a Linux service adapter that monitors machine resources.

- `oxidepm guard status` prints a JSON object with `schema_version` set to 2.
  It includes the combined `state`, a `metrics` object keyed by metric name,
  the `slots` map keyed by pool name, and the latest changes in `slot_reasons`.
  With `--json`, the CLI places the status object under `result`.
- `oxidepm guard explain` prints one reason per metric, including the last
  value and the applicable threshold when available.
- `oxidepm guard gate` prints one pool name and slot count per line. With
  `--json`, the CLI returns the counts under `result.slots`.

The `ledger`, `space`, `hold`, and `yield` subcommands are declared and
return an unavailable message.

## Configuration

Write `config.toml` in `$OXIDEPM_HOME/adapters/state/guard/` before enabling Guard.
The service reads it on startup. A missing or empty file uses defaults. An
invalid file prevents startup and a named error is written to the adapter's
stderr log at `$OXIDEPM_HOME/adapter-logs/guard/stderr.log`.

```toml
protected_paths = ["/srv/build/evidence"]
sample_interval_seconds = 10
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

Mount names, pool names, and tag segments use 1 to 64 ASCII letters, digits,
underscores, or hyphens and cannot begin with a hyphen. Colons may separate
segments within a Guard tag of up to 64 bytes. Paths may not contain `..`
components or control characters. Paths are validated as text at startup.

Unknown keys and invalid values prevent startup.

Guard may write only its own state directory. It may read that directory and
five machine files: `/proc/loadavg`, `/proc/meminfo`, `/proc/pressure/cpu`,
`/proc/pressure/memory`, and `/proc/pressure/io`. Configured paths are
declarations and do not widen this grant.
Mount space is sampled using `statfs` with ordinary path traversal permissions.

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

## State

Guard creates `state.json` alongside `config.toml` with owner-only permissions.
Version 2 stores the last combined state, metric readings and levels, miss
counts, and any slot counts, active rules, and change history. Earlier version
2 files may omit slot data. Guard upgrades version 1 state files on the next
save. Guard restores saved levels and slot counts on startup, applies the
configured bounds, and starts fresh dwell and release timers.
Guard syncs a temporary file in the same directory, renames it over the
destination, and syncs the directory. Startup reads the committed file.
Invalid state or an unsupported schema version prevents startup and leaves
the file intact.
