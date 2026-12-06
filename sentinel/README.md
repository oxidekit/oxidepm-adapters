# Sentinel

Sentinel tracks operational conditions for OxidePM apps that opt in. It records transitions in private
adapter state and labels each entry **would publish**. The ledger is local and has no recipients.

## Enable and configure

Import a Sentinel adapter package, then enable it with the permission fingerprint shown by
`oxidepm adapter info sentinel`. Sentinel requests status and receives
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
wrong_suppress_secs = 86400
wrong_lowers_severity = true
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

## Keyring health

Sentinel can check whether the session's Secret Service is running and whether its
default collection is locked. The rule is disabled by default.

Give the OxidePM daemon the absolute path to the session bus socket. For the systemd
user service, run `systemctl --user edit oxidepmd.service` and add this drop-in.

```ini
[Service]
Environment=OXIDEPM_SESSION_BUS=%t/bus
```

Restart with `systemctl --user restart oxidepmd.service`. For example, the value can
be `/run/user/1000/bus`. The daemon checks that the socket exists, belongs to the
daemon user and is outside the OxidePM home when Sentinel starts.

Enable the check in Sentinel's `config.toml`.

```toml
[rules.keyring]
enabled = true
interval_secs = 60
```

The minimum interval is 10 seconds. Sentinel checks on the first poll and again on
the next regular poll after the interval elapses. Accept the updated Sentinel
permission fingerprint to pass the variable and allow connections to that one
socket.

Sentinel uses four read-only D-Bus calls. It calls `Hello` and `NameHasOwner` on
the bus daemon, `ReadAlias("default")` on the Secret Service, and
`org.freedesktop.DBus.Properties.Get` for the collection's `Locked` property.
The calls do not request service activation.

- `locked` raises a warning for the default collection.
- `absent` raises a warning when the Secret Service or its default collection is
  missing. A checked service that was previously present can report that it stopped.
- `unlocked` clears the warning.
- `unknown` appears in `oxidepm sentinel status` for a failed check, with the
  error kind or `bus not configured`. It leaves existing warnings in place and
  raises no new alert.

Sentinel never reads, prompts for, stores or types a password or any secret. It
never calls `Unlock`, `GetSecret`, `SearchItems` or any write method. The person
enters the password directly in the keyring's own prompt when needed.

## Keyring unlock hook

Sentinel can ask for approval when it detects a locked keyring. Accept the updated
Sentinel permission fingerprint to subscribe to the `approval` event family. It
delivers changes to Sentinel's own approvals. The keyring check and this hook must
both be configured.

1. Add the named hook to Sentinel's `config.toml`. The name uses 1 to 32 lowercase
   ASCII letters, digits or hyphens. The TTL defaults to 600 seconds and accepts
   60 to 3,600 seconds, up to the daemon's configured limit.

   ```toml
   [rules.keyring]
   enabled = true

   [rules.keyring.unlock_hook]
   name = "desktop"
   ttl_secs = 600
   ```

2. Put one `name=command` entry per line in
   `~/.config/oxidepm-sentinel-hook/hooks.conf` (or under `$XDG_CONFIG_HOME`).
   Keep this file private. For example, if you already have an unlock program at
   that path, use `desktop=/home/me/bin/unlock-session-keyring`. Start
   `helpers/run-unlock-hook.sh` as yourself in the terminal where you want the
   prompt. It uses `oxidepm`, `jq`, `flock` and the standard Linux utilities.
3. On a confirmed lock, Sentinel sends this request for the example hook. The
   digest is SHA-256 of the kind, a newline and the hook name. Sentinel requests
   at most once per locked episode and once per 30 minutes. The checkpoint keeps
   that limit across restarts.

   ```json
   {
     "type": "approval.request",
     "kind": "sentinel.keyring-unlock",
     "subject": "desktop",
     "subject_sha256": "bbc69fa2df32395fe2daf42b3e952f42150eaede3020e8f0c1ce17a4bed3d102",
     "purpose": "Run the keyring unlock helper named desktop. The helper asks you for the password; Sentinel never sees it.",
     "ttl_secs": 600
   }
   ```

4. Find the ID in `oxidepm approvals list` or the Sentinel item. Review it and use
   `oxidepm approvals approve ID` from a terminal on the main socket. Sentinel
   claims the matching approval once and writes
   `$OXIDEPM_HOME/adapters/state/sentinel/hooks/ready/desktop.json` after the
   daemon confirms the claim. A declined, expired or cancelled approval only
   updates the item. Sentinel acts on approvals requested by the running service.
5. The helper checks the daemon with `oxidepm --json approvals show ID`. It
   requires a consumed approval of kind `sentinel.keyring-unlock` for that hook
   from `adapter:sentinel`. It records the ID in its own done list, runs the
   configured command with a 60-second timeout, removes the signal and prints
   one status line. The command uses the helper's terminal for input and output.
   Type the password there if your command prompts for it. Approvals bind the
   hook name, and the helper reads its command from the current config.

A process running as the same user can forge the signal file. The helper treats
that file as a notification and checks the daemon for a matching consumed
approval. The command comes exclusively from your helper config. Log lines,
alerts and approval text supply no arguments or substitutions to it. Sentinel
does not start the helper, and the helper script itself does not connect to the
session bus.

## Live log rules

Add `[[log_rules]]` entries to the same `config.toml`. Select exact app names and supply
one case-sensitive `literal` substring or one `regex`. Regexes use Rust's `regex` crate.
Sentinel ignores lines over 1,024 UTF-8 bytes and matches each line independently.

```toml
[[log_rules]]
name = "queue-pressure"
regex = 'queue depth [0-9]+ exceeds limit'
apps = ["worker"]
window_secs = 60
count = 3
debounce_secs = 120
action = "notify"
```

Each rule counts distinct matching lines per app within `window_secs` using the daemon's
capture timestamps. A report stays visible for at least one window. The rule starts
counting fresh lines after the longer of `window_secs` and `debounce_secs`. Omit
`debounce_secs` to use a single window. Sentinel accepts up to 32 custom rules, 32 app names
per rule and counts from 1 to 32. Durations are in seconds and at most 86,400. Patterns
are limited to 512 bytes.

| Action | Effect |
| --- | --- |
| `flag` | Show the match in `oxidepm sentinel items`. |
| `notify` | Show the item and record transitions in the local would-publish ledger under its debounce and rate limit. |
| `hold` | Show the item and request an app hold with expiry. Set `hold_secs` to override the default of 300 seconds. The hold gates future starts and crash restarts. The current process keeps running. |

The hold action needs the manifest's admission grant, which the enable fingerprint covers.
The daemon authorizes each request and keeps any hold owned by another actor. Cluster
instances can raise items. The daemon's admission API accepts holds at the cluster level,
so Sentinel reports a refusal when the emitting instance is the hold target.

The built-in rules all start disabled. To enable a rule, set `enabled = true` and provide
`apps` in the corresponding table. Built-in rules use `flag`, a 60-second window and a
300-second debounce. Set `action` and `hold_secs` in the same table to override them.

| Table | Matches | Count |
| --- | --- | --- |
| `[log_pack.authentication]` | Waiting for authentication | 1 |
| `[log_pack.login_loop]` | Login requests and prompts to open a URL | 3 |
| `[log_pack.quota]` | Quota, HTTP 429 or rate-limit text | 1 |
| `[log_pack.stuck_prompt]` | Waiting for input, prompt timeout or a request to press Enter | 1 |
| `[log_pack.keyring_prompt]` | Keyring unlock messages or a D-Bus autolaunch failure | 1 |
| `[log_pack.secret_shape]` | Private key headers and GitHub, AWS, Slack or long `sk-` token shapes | 1 |

Items and ledger records show `log:<app-id>:<line-sequence>:<capture-ms>` evidence IDs.
Only the private `log-evidence.jsonl` file stores snippets. It retains a fixed diagnostic
phrase when recognized and redacts the rest of each line, including control characters
and newlines. Snippets have a 120-character limit. The file rotates at 256 KiB and keeps
one previous segment. Live delivery is best effort and may omit lines under load.

## Canaries and secret shapes

Run `oxidepm sentinel canary new deployment-check` to create a synthetic token. Copy the
value from that response into an app-owned test file or other test data that could reach
the app's logs. Sentinel can write only to its own state directory, so place the token
yourself. Names use 1 to 32 lowercase ASCII letters, digits or hyphens. Sentinel accepts
up to 32 names and prints each new token once in the selected output format. The private
`canaries.json` registry stores the name, creation time and SHA-256 digest. With
`--dry-run`, `canary new` prints a placeholder and skips registration.

Canary detection runs on the live logs of apps that opt in with `log_stream = true`, subject
to their configured log level filters. A registered token raises a Critical `canary:NAME`
item for the app. An unregistered token of the same shape raises a Warning
`canary_unknown` item. `canary list` shows each name, creation time in Unix milliseconds
and its total matching line count. `canary remove NAME` removes the registration. Later
appearances of that token count as unknown. An item counts matching lines in the current
episode, retains up to 32 recent evidence IDs and expires after 60 seconds without a hit.

To watch for private key headers and common credential shapes, enable the optional
`secret_shape` pack rule for the apps you want to check:

```toml
[log_pack.secret_shape]
enabled = true
apps = ["worker"]
```

For either kind of match, Sentinel records the app label, the canary name or rule ID,
and evidence IDs with line sequence numbers. The token, the matched secret shape and any
surrounding log text are absent from Sentinel's items and outputs. Evidence stores only
`[redacted]` for these lines. The original line can still appear in the app's own log.
Both checks ignore delivered lines longer than 1,024 UTF-8 bytes and evaluate each line
separately. Before delivery the daemon scrubs known environment values and can truncate
longer lines. The full shape has to reach Sentinel in a single line.

## Login circuit breaker

The breaker is off until you add `[login_breaker]`. It counts authentication, login and
URL-open lines per listed app, using the same text as the built-in authentication and
login-loop rules. Enable `log_stream = true` for each app that the breaker should watch.

```toml
[login_breaker]
apps = ["worker"]
count = 3
window_minutes = 2
hold_secs = 300
```

When an app reaches `count` within `window_minutes`, Sentinel asks the daemon for a hold
with an expiry `hold_secs` into the future. After the daemon confirms the hold, Sentinel
requests a stop for the emitting app's numeric ID. The daemon stops that app's process group.
If the hold is refused or unconfirmed, Sentinel reports the outcome and leaves the process
running. If the stop is refused or unconfirmed, the hold remains until cleared or expired.

For a cluster, list the instance names to watch, such as `worker-0`. An instance trip sets
the hold on its cluster parent, which gates new starts and crash restarts for every instance.
The stop request targets only the instance that tripped. Its siblings keep running. If the
daemon refuses to stop the instance on its own, the item reports the refusal and the cluster
hold expiry.

`oxidepm sentinel items` shows the trip, the action outcome and the contributing line IDs.
`oxidepm status --json` shows the effective hold expiry. The breaker counts fresh lines
after the longer of the window and hold duration.

### Lifecycle grant

The `lifecycle` host level includes all read requests and allows stopping, restarting and
reloading unprotected apps that list Sentinel. The breaker uses this level for its stop
request. Holds use the separate `admission` grant. Review both capabilities with
`oxidepm adapter info sentinel` and approve the fingerprint when enabling the adapter.
Use `oxidepm adapter enable sentinel --level read --accept <fingerprint>` to retain live
log access and admission with a read host level. In that mode a configured breaker reports
that it requires the lifecycle grant and makes no hold or stop request.

## Commands

All commands support the global `--json` flag.

| Command | Result |
| --- | --- |
| `oxidepm sentinel status` | Show the status source, open-item count and retained ledger count. |
| `oxidepm sentinel items [ID]` | Show current observations, evidence IDs, operator feedback and attached explanations. |
| `oxidepm sentinel sent` | Show retained would-publish entries and their evidence IDs. |
| `oxidepm sentinel stats` | Show alert and feedback counts and the wrong rate per rule. |
| `oxidepm sentinel bar` | Print the current bar feed as JSON. |
| `oxidepm sentinel resolve ID [NOTE...]` | Close an item and, if previously recorded, queue a resolution under the rate limit. |
| `oxidepm sentinel wrong ID [NOTE...]` | Mark an item as a false alarm and suppress its alerts for the configured window. |
| `oxidepm sentinel attach ITEM_ID EXPLANATION_JSON` | Attach a checked explanation to a current item. |
| `oxidepm sentinel canary new NAME` | Register a synthetic canary and print its token. |
| `oxidepm sentinel canary list` | Show registered names, creation times and matching line counts. |
| `oxidepm sentinel canary remove NAME` | Remove a canary registration. |

`sent.jsonl` is append-only and rotates at 64 KiB. Sentinel retains one previous segment,
`sent.jsonl.1`. Records carry a sequence, a timestamp in Unix milliseconds, the transition,
an empty recipient list and evidence identifiers. Sentinel keeps live items and their alert
baselines in `items.json` so restarting the adapter or rotating the ledger preserves deduplication.
Evidence IDs include `event:<sequence>:<observed-ms>` for lifecycle events and
`status:<observed-ms>:<app-id>` for status samples. Host samples use
`probe:<rule>:<observed-ms>:<subject>`, where the subject is `host` or the configured disk path.

## Feedback and false alarms

Use the ID from `oxidepm sentinel items` to give feedback on an individual item. The
`resolve` command closes the current episode until the condition clears. The `wrong`
command starts a suppression window for that ID. The window survives an adapter restart
and a condition that clears and returns. Set `wrong_suppress_secs` between 60 and 604,800
seconds. The default is 86,400 seconds (24 hours). Marking an item wrong again restarts its window.

After the window, a still-present or returning item can record a new alert under the normal
debounce and rate limit. With `wrong_lowers_severity = true`, Critical alerts for a remembered
false alarm are capped at Warning. Warning alerts stay at Warning. Live items show their
measured severity. Sentinel remembers up to 256 false alarms, dropping the earliest expiration
when a new mark would exceed the limit. It forgets absent items once their window expires.

Each accepted feedback command appends the time in Unix milliseconds, the item ID, rule kind,
subject label, verdict and optional note to the private `feedback.jsonl` file. The note is
operator text. Sentinel removes control characters and keeps up to 200 characters. The file
rotates at 256 KiB and retains one previous segment, `feedback.jsonl.1`. The global
`--dry-run` flag previews either command without writing Sentinel state. Feedback is a human action.
AI actors cannot use these verbs.

`oxidepm sentinel stats` counts NEW and WORSENING alerts and accepted `resolve` and `wrong`
commands by rule. Each named log rule has its own row. Counts start when this version first
records an alert or accepts feedback, and survive both log rotation and adapter restarts.
The wrong rate divides wrong marks by alerts sent. It is shown as a percentage with one decimal
or as `n/a` when the rule has sent no alerts. With `--json`, `wrong_rate` is a numeric percentage
or `null`.

## Explanations

A person or timer can attach a follow-up from the JSON result of `explain show`.
Use the item ID from `sentinel items` and pass the result as one argument.

```sh
explanation=$(oxidepm explain show EXPLANATION_ID --json | jq -ce '.result')
oxidepm sentinel attach ITEM_ID "$explanation"
```

The input is the `explain show` result with `explanation_id`, `bundle_id`, `created`,
`answer`, `label`, and `tokens`. Sentinel checks the fixed Explainer label and
refuses extra fields or records over 8 KiB. Every cited evidence ID must belong
to the current item. The follow-up appears under **Model suggestion, unverified.**
in `sentinel items` and in the item's optional `explanation` field in `feed.json`.
The summary and next check escape markup characters. When the full JSON item
list exceeds the reply limit with its explanations, use `sentinel items ID
--json` for the follow-up on a specific item.

Alerts are published as soon as they are due. A follow-up never changes an alert,
and the spool, inbox and bar status text carry only the alert data. Use
`oxidepm sentinel wrong ID` to mark an item as a false alarm.

`--dry-run` validates the record and its evidence without saving or publishing
anything. Sentinel keeps one follow-up per item in private `explanations.json`
and drops the oldest attachment after 256 items. A resolution keeps the record
until it is replaced or evicted.

## Outputs

Sentinel publishes files under
`$OXIDEPM_HOME/adapters/state/sentinel/`, using `$HOME/.oxidepm` when
`OXIDEPM_HOME` is unset. Publication follows the checkpoint and ledger writes.
The `sentinel status` command reports output errors since startup and the
number of ledger records omitted from the spool by its rate limit. A failed
output write leaves the committed state available. Sentinel logs each distinct
output error once per run.

| File | Contents |
| --- | --- |
| `feed.json` | An atomic snapshot written at startup, on every checkpoint update and after a follow-up is attached. It includes counts by severity, the total number of open items and the top open items ordered by severity then age. Open means present with no operator feedback. |
| `alerts/<sequence>.json` | One atomic alert record per spooled transition. The filename uses a 20-digit, zero-padded ledger sequence. The decimal string `delivery_id` identifies that transition across restarts. Records are at most 2 KiB. |
| `alerts/snapshot.json` | A reserved resync snapshot with the same data as `feed.json` except for bar display fields and attached explanations. |
| `inbox/<app>.jsonl` | One alert record per line for each new ledger transition, including records omitted from the spool by the rate limit. Sentinel rotates each inbox at 64 KiB and retains one previous segment with the suffix `.1`. |

The `alerts/` directory keeps the same inode across writes and restarts. Sentinel
replays unprocessed records from the retained ledger when it reopens state.
Readers can ignore dot-prefixed staging files and use `snapshot.json` after a
gap. Sentinel tracks spool progress and the recent rate window in the private
`.spool-progress.json` file alongside the feed. Rate-limited transitions still
have ledger sequence numbers, so both rate limiting and retention can leave
gaps between spool filenames.

Inbox filenames use app names of 1 to 64 ASCII letters, digits, dots, underscores
or hyphens. `_host.jsonl` is reserved for host items. The `id-<number>.jsonl`
namespace is reserved for apps whose names cannot be used as inbox filenames.
App runners can tail the current file at startup and on heartbeat, using the
rotated segment to catch up.

The [feed schema](schemas/sentinel-feed.schema.json) and
[alert schema](schemas/sentinel-alert.schema.json) describe version 1.
Timestamps use Unix milliseconds. Unknown numeric readings are `null`.
The feed lists up to `bar_top_items` items, and the full counts include items
beyond that limit. A quiet feed has `text: "ok"`, `class: "ok"` and an empty item
list. Published text strips control sequences and invisible formatting. The
app label is capped at 64 characters. These outputs omit item details, daemon
reasons, feedback notes and log snippets. Log matches appear with evidence IDs.

These are the defaults for the optional `config.toml` settings.

```toml
[outputs]
spool_keep = 512
spool_rate_per_kind_per_min = 6
bar_top_items = 5
```

`spool_keep` accepts 16 through 4,096 records. The reserved snapshot is separate
from this count. `spool_rate_per_kind_per_min` accepts 1 through 60 records per
rule kind over a rolling minute. `bar_top_items` accepts 1 through 20 items.

`oxidepm sentinel bar` prints the feed as one line of JSON. With `--json`, the
document is the command result. Widgets can read the feed directly with
`cat` or `jq` to avoid the daemon round trip. [Omarchy and Waybar setup](docs/omarchy-command-widget.md)

## Reference

See the [Sentinel reference](../docs/recipes/sentinel.md) and the
[Run an agent fleet safely](../docs/recipes/agent-fleet.md) walkthrough for a
short command summary and worked example.
