# Sentinel

Sentinel tracks operational conditions for OxidePM apps that opt in. It records transitions in private
adapter state and labels each entry **would publish**. The ledger is local and has no recipients.

## Enable and configure

Import a Sentinel adapter package, then enable it with the permission fingerprint shown by
`oxidepm adapter info sentinel`. Sentinel asks the daemon for read-only status and receives
lifecycle events for opted-in apps. It may write only its state directory, and may read that directory, `/proc/loadavg` and
`/proc/meminfo`.
It requires sandbox enforcement for filesystem access, networking and process spawning.
A Linux host must support pathname Unix socket restrictions to enable this grant.

In the app's TOML configuration, add the opt-in table under the app entry.

```toml
[apps.adapters.sentinel]
```

Live stdout and stderr access requires OxidePM 0.5.0-rc.4 or later and explicit consent
to the `log` permission. Check the grant with `oxidepm adapter info sentinel`, then
accept the fingerprint when enabling Sentinel. An upgrade that adds live log access
requires fresh consent. Opt in each app by applying its configuration with
`log_stream = true` in `[apps.adapters.sentinel]`. Omit `log_levels` to receive all levels,
including unclassified output. The daemon starts delivery at a new line boundary.

For an optional configuration, place `config.toml` in
`<OXIDEPM_HOME>/adapters/state/sentinel/` and restart the adapter. The following settings are the defaults.

```toml
poll_interval_secs = 60
debounce_ms = 5000
rate_limit_secs = 300
value_step = 1
```

The poll interval and value step must be positive. Zero disables debounce or rate limiting
when used for the corresponding setting. Sentinel polls on startup and at the configured
interval. A failed poll leaves the last known observations in place. The crash-loop value is
the daemon's restart count.

A stable new item records **NEW**. Increased severity or a value increase of at least
`value_step` since the last recorded alert records **WORSENING**. Stable recovery records
**RESOLVED** for a previously recorded item. The per-item rate limit applies to each transition.

## Rules

Configure rules in `[rules.<name>]` tables in `config.toml`. Set `enabled = false` to turn off
an app rule. Set `threshold` to a positive integer for a numeric threshold.

| Rule | Input | Threshold | Default |
| --- | --- | --- | --- |
| `crash_loop` | Lifecycle event or terminal crash-loop state | Daemon's crash-loop decision | Enabled |
| `stuck` | Seconds since output for a running or unhealthy app | At least `threshold` seconds | Enabled, 900 s |
| `tree_cpu` | CPU use across the process tree | At least `threshold` percent, with 100 representing one core | Enabled, 200% |
| `tree_ram` | Summed resident memory across the process tree | At least `threshold` MiB | Enabled, 1,024 MiB |
| `memory_limit_near` | Leader resident memory and the app's memory limit | At least `threshold` percent of the limit | Enabled, 80% |
| `unhealthy` | App state | Daemon reports the app unhealthy | Enabled |
| `held` | Effective hold or waiting state | Daemon reports a hold or the app is waiting to start | Enabled |
| `stale_heartbeat` | Time since the last complete status poll, or since Sentinel started | At least `threshold` seconds | Enabled, three poll intervals (180 s by default) |
| `load` | One-minute load average from `/proc/loadavg` | At least `threshold` hundredths of load | Disabled, 400 (load average 4.00) |
| `swap` | Used percent from `SwapTotal` and `SwapFree` in `/proc/meminfo` | At least `threshold` percent | Disabled, 80% |
| `disk` | Available space for an unprivileged user on the filesystem containing each configured path | Below `threshold` MiB | No paths configured, 1,024 MiB per path |

An app that has not written output is timed from the start of its current output capture.
Set `stuck_after_secs` under `[apps.adapters.sentinel]` to override the age for that app.
Set `quiet = true` in the same table to skip the stuck rule for the app. Sentinel receives
these values in lifecycle events and remembers them across service restarts. If status lists
an override before Sentinel receives its value, the stuck rule waits for a lifecycle event.
A gap in a running app's output or tree measurements preserves its last observation.

For disk floors, use absolute paths on local filesystems. A mount can override the global
disk threshold or set `enabled = false` to skip that path. Set `enabled = false` in
`[rules.disk]` to skip every path.

```toml
[rules.disk]
threshold = 1024

[rules.disk.mounts."/"]

[rules.disk.mounts."/mnt/data"]
threshold = 4096
```

Each failed host probe produces an `unknown` item with the error kind. Disk item values are
the number of MiB below the configured floor. Set `enabled = true` in `[rules.load]` or
`[rules.swap]` to turn those probes on.

## Commands

All commands support the global `--json` flag.

| Command | Result |
| --- | --- |
| `oxidepm sentinel status` | Show the status source, open-item count and retained ledger count. |
| `oxidepm sentinel items` | Show current observations, evidence IDs and any operator feedback. |
| `oxidepm sentinel sent` | Show retained would-publish entries and their evidence IDs. |
| `oxidepm sentinel resolve ID` | Close an item and, if previously recorded, queue a resolution under the rate limit. |
| `oxidepm sentinel wrong ID` | Mark an item as a false alarm and suppress it for the current episode. |

Both feedback commands suppress the current episode until the condition clears.
The global `--dry-run` flag previews either command. Feedback applies to individual items.

`sent.jsonl` is append-only and rotates at 64 KiB. Sentinel retains one previous segment,
`sent.jsonl.1`. Records carry a sequence, a timestamp in Unix milliseconds, the transition,
an empty recipient list and evidence identifiers. Sentinel keeps live items and their alert
baselines in `items.json` so restarting the adapter or rotating the ledger preserves deduplication.
Evidence IDs include `event:<sequence>:<observed-ms>` for lifecycle events and
`status:<observed-ms>:<app-id>` for status samples. Host samples use
`probe:<rule>:<observed-ms>:<subject>`, where the subject is `host` or the configured disk path.
