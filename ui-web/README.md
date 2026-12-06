# OxidePM web adapter

The web adapter exposes process status and lifecycle controls over HTTP and streams lifecycle events over WebSocket. The listener checks the Host and Origin headers. Supply its configured access key with the `X-API-Key` header for authenticated HTTP routes.

See the [view API reference](docs/VIEW-API.md) for routes, source formats, and limits. Owners can submit confirmed answers to choice questions. Core approvals are decided in a terminal. [Who can answer](docs/VIEW-API.md#who-can-answer)

## Controls

Set `controls = true` at the top level of the web adapter's `config.toml`
and restart the adapter to enable the stop-tree and requeue API routes.
Both take a numeric app ID. Request the daemon's dry-run plan first, then
send a single-use confirmation to run the action. The daemon applies the
adapter's lifecycle grant and records the request in its audit log.
[Controls API](docs/VIEW-API.md#controls)

## Dashboard

With the web adapter enabled, open `http://127.0.0.1:9615/` in a browser,
using the configured listening address and port if they differ.
`oxidepm web` prints a newly generated key once, and the adapter keeps
it in its private `config.toml`. Paste the key and select **Connect**.
On loopback you can also open
`http://127.0.0.1:9615/#key=<key>`. The browser keeps the fragment out of
HTTP requests and server access logs. The page removes it from the
address bar and stores the key in the tab's `sessionStorage` when
available. Use **Forget key** to clear it and disconnect. The page also
clears the key if an API request returns HTTP 401.

The dashboard sends the key with each data request in `X-API-Key` and
offers it as an authentication subprotocol on the WebSocket. Using an
explicit key instead of a cookie keeps the browser from supplying an
ambient credential to requests initiated by another site.

An accepted Host can load the static HTML, script, stylesheet, and
`/api/health` with GET and without the key. The shell contains the
interface and route names. App and feeder data, event streams, and writes
all require authentication. The adapter checks Host first. On writes
and WebSocket upgrades it accepts an absent Origin, the configured
`origin`, or the HTTP Origin formed from the exact accepted Host and
port. The configured origin also enables CORS for a separate frontend.

The Content Security Policy limits scripts, styles, and connections to
the origin serving the dashboard.

```text
default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'
```

The page opens on Lanes and refreshes on lifecycle events, with a
10-second poll while the tab is visible. Below 640 px, rows and panels
stack in one column with 16 px side gutters. The page follows the
browser's light or dark preference.

Select a lane to see its wait reason, verdict, last commit, brief,
dependencies in both directions, and process-tree totals. The detail
shows when a runner file became stale. Brief and verdict links appear as
text. For lanes backed by an app, the detail loads the last 100 log lines
and strips ANSI sequences for display. Select **Refresh** for a fresh tail.

In **Questions**, select a choice or submit a free-text answer when the
question allows it. **Accept default** becomes available after the deadline
when the question has a valid default. Each submission gets a fresh,
single-use confirmation from the adapter. The dashboard shows the result
and refreshes the inbox after each attempt. Approval questions display the
command to run in a terminal.

### Browser smoke test

With the neighboring core checkout available, run the browser target from
the workspace root. It starts a fresh Chromium profile under the test
home and connects only to the loopback dashboard in a real daemon fixture.
Set a screenshot directory to keep PNGs for the Lanes, Machine, and
Questions tabs at 390 × 800 and 1280 × 800.

```sh
OXIDEPM_REQUIRE_BROWSER=1 OXIDEPM_BROWSER_SHOTS_DIR="$PWD/dashboard-shots" \
  cargo test -p oxidepm-adapter-ui-web --locked --offline --test browser -- --nocapture
```

The test looks for `chromium`, `chromium-browser`, or `google-chrome` on
`PATH` and uses the system `base64` command to save the PNGs. When none of
the browsers is installed, the test skips unless
`OXIDEPM_REQUIRE_BROWSER=1` is set.

## Lanes

Use `GET /api/lanes` or `oxidepm web lanes` to see registered apps and lane runner records together. The HTTP route requires the web access key and an allowed Host. The command prints one line per lane with its name, state, agent, and wait reason. With `oxidepm web lanes --json`, the CLI puts the HTTP document in its standard `result` field. If the document exceeds the command's relay limit, retrieve it through the HTTP route.

The web adapter builds this view from the daemon's `status` and `status_snapshot` reads and its own lane files. The core's `status --lanes` placeholder is independent of the web view.

### Writing lane records

A runner writes one record per lane into `$STATE/sources/lanes/<lane>.json`, where `$STATE` is the web adapter's state directory (`$OXIDEPM_HOME/adapters/state/ui-web`). The record's `name` joins it to an app with the same name. The newest valid file wins if several records have that name. A record without an app is listed as a separate lane and defaults to `queued`.

Write the complete JSON to a temporary name in the same directory with mode `0600`, then rename it atomically to the final `.json` name. Use the [lane record schema](schemas/lane.schema.json) for writer validation. Set `schema` to `1` and provide a nonblank `name`. A record can list up to 64 dependencies. Names in records can be up to 128 characters.

The adapter considers the newest 256 eligible files and counts older entries beyond that limit as rejected. It accepts regular files owned by its user with no group or world write permission. Files can contain up to 256 KiB of JSON with eight levels of objects or arrays. The reader removes control characters and limits text values to 2 KiB. It removes fields with secret-related names at every depth and reports how many it removed. Use descriptive text and keep credentials out of field values.

### Reading the lane document

The [lane document schema](schemas/lanes-document.schema.json) describes the response. The document includes `schema`, the generation time `generated_at` in RFC 3339, a `lanes` array, and the dependency `edges` with `from` and `to` names. `sources` reports daemon availability, whether the runner directory was found, how many files were accepted or rejected, and the number of redacted keys. A failed daemon request returns an error using the API's usual status and error code.

- `id` identifies the registered app and is null for a file-only lane. `project` and `agent` use the app's `project:<name>` and `agent:<name>` tags when present and otherwise use the runner fields.
- `state` is the daemon's state for a registered app and the runner's state for a file-only lane. `tries` counts daemon restarts and is zero for a file-only lane.
- `waits_on` lists the app's configured dependencies followed by any additional names from the runner. `wait_reason` uses the daemon's hold reason, the daemon's wait reason, or the runner's reason in that order. Every non-running row has a fallback reason. An expiring daemon hold sets `hold_until` in RFC 3339.
- `last_output_secs` counts seconds since the app last produced output when a measurement is available. `tree` reports `process_count`, `cpu_percent`, and `memory_bytes` for the process tree. A running lane is `stuck` once measured output silence reaches the configured threshold.
- `last_commit` contains the runner's `hash`, `subject`, and RFC 3339 `at`. `verdict` contains a state of `pending`, `pass`, `fail`, or `hold` and an optional plain-text `link`. The adapter displays the link as supplied text and leaves fetching to the caller.
- `brief_link` carries the runner's optional brief reference as plain text.
- `stale_since` is the time the runner file passed its freshness threshold, calculated from its modification time. It is null for fresh or absent files.

Set these thresholds in the web adapter's `config.toml`. Both settings accept 30 to 86400 seconds. The values below are the defaults.

```toml
[lanes]
stuck_after_secs = 600
stale_after_secs = 300
```

## Machine

`GET /api/machine` returns `status`, `stale_since`, and `data`. Supply the
access key and an allowed Host. When the source is available, `data` contains
the sanitized `result` object from `oxidepm --json guard status`. It includes
the combined Guard state, per-metric readings, and any slot counts and change
reasons. Machine data follows the [machine source schema](schemas/machine.schema.json).
The reader accepts schema version 2 and later with a string `state` and an
object `metrics`. When the file is unavailable, `data` is null.

## Agents

`GET /api/agents` requires the access key and an allowed Host. The response
uses the same `status`, `stale_since`, and `data` fields. The `data` object
contains three arrays.

- `slots` contains entries with a `pool` name and nonnegative integer `used`
  and `max` counts.
- `resets` contains entries with an `agent` name and an RFC 3339 `resets_at`.
- `holds` contains active holds from the daemon snapshot, including the
  `app` name, numeric `id`, cleaned `reason`, and RFC 3339 `until` or null
  for an indefinite hold. Every hold has `"source": "daemon"`. The daemon's
  snapshot is shared with the lane view and cached for up to one second.

Fleet can publish slots and resets using the [agents source schema](schemas/agents.schema.json).
Write both lists, using empty arrays when applicable. When `agents.json` is
missing, the lists are empty and `status` is `ok` if the daemon snapshot could
be read. If the file is invalid or unreadable, `status` is `unavailable` and
any holds from the daemon are still included. If the snapshot is unavailable,
the holds list is empty and valid file data is still served.

## Sources and staleness

Write sources under `$OXIDEPM_HOME/adapters/state/ui-web/sources/`, using
`~/.oxidepm` when `OXIDEPM_HOME` is unset. The reader uses fixed filenames and the roadmap filename pattern below.

| Config table | Filename |
| --- | --- |
| `sources.machine` | `machine.json` |
| `sources.agents` | `agents.json` |
| `sources.items` | `items.json` |
| `sources.questions` | `questions.jsonl` |
| `sources.roadmap` | `roadmap-NAME.json` |
| `sources.presence` | `presence.json` |

In `config.toml`, the source freshness limit defaults to 120 seconds
(600 for presence) and accepts 10 to 86400 seconds. For example, configure the machine source as
follows.

```toml
[sources.machine]
stale_after_secs = 60
```

An available source has `status` set to `ok`. When the file is older than its
limit, `stale_since` is the file's modification time in RFC 3339. It is null
for fresh files. Source errors are reported in the JSON response with HTTP 200.

Keep credentials out of source values. The
[view API reference](docs/VIEW-API.md#source-files) lists file permissions,
size limits, and writer contracts.

## Roadmap and presence panels

The panels read reports from
`<OXIDEPM_HOME>/adapters/state/ui-web/sources/`. The web adapter reads
these files and does not write to them. The existing web access key
protects all three endpoints.

Each `roadmap-NAME.json` contains the complete [public ledger export][export-schema]
for that name, with `next_after` set to null. Keep up to eight ledgers in
the directory. Each file may be up to 192 KiB. The Roadmap tab displays
public progress, evidence and live readings. `GET /api/roadmap` lists
the names and percentages. `GET /api/roadmap/NAME` serves one export.
The `[sources.roadmap]` threshold applies to each file's modification
time.

Run the roadmap feeder as the OxidePM user with an enabled Ledger
adapter, `oxidepm` and `jq` on `PATH`. For example, from the `ui-web`
directory, start it as a managed app with a 60-second interval.

```sh
oxidepm start feeders/feed-roadmap.sh --name view-feed-roadmap -- release 60
```

The feeder follows the export cursors and publishes a mode-0600 file by
atomic rename after all pages arrive. After three consecutive failures
it exits with status 1 and leaves the last published file to go stale.
Use the same OxidePM home for the feeder and daemon. See the
[ledger timer example][export-timer] for running a publisher from a user
service. Use the paginating feeder for ledgers with more than one export page.

Fleet is the intended producer of [`presence.json`][presence-schema].
The document has `schema: 1`, `generated_at` in Unix milliseconds and up
to 16 `hosts`. Each host has a `host` label, an `updated_at` timestamp
and up to 32 `agents`. An agent reports its label, `state` and `stuck`
flag. It can include terminal and model labels, an account mask such as
`ab***-***`, an identity-check timestamp, a meter percentage and a
last-output timestamp. Labels use ASCII letters, digits and `._:-`.
Account masks contain up to 24 characters, with at most four consecutive
letters or digits and no `@`. Store the file with mode 0600. Presence is
displayed as reported.

`GET /api/presence` includes each host's age and stale flag, and each
agent's identity-check age when available. The server uses its own
clock. A host becomes stale when its age exceeds the document's optional
`stale_after_secs` (30 to 86400). When absent, the host limit comes from
`[sources.presence]`, which defaults to 600 seconds. The report file's
`stale_since` uses the configured file limit and its modification time.

A missing report returns `{"status":"unavailable"}`. A rejected report
uses the reason `bad_shape`. When other ledgers are available, the index
lists a rejected ledger with its name and unavailable status.

[export-schema]: ../ledger/schemas/ledger-export.schema.json
[export-timer]: ../ledger/examples/export-timer.md
[presence-schema]: schemas/presence.schema.json

## Feeders

The Guard feeder runs as your Linux user outside the adapter sandbox. It
needs `oxidepm` and `jq` on its PATH and an enabled Guard adapter. From the
`ui-web` directory, run it as an OxidePM-managed app.

```sh
oxidepm start feeders/feed-guard.sh --name view-feed-guard
```

If you use a custom OxidePM home, pass it to the app with
`--env "OXIDEPM_HOME=$OXIDEPM_HOME"`. Pass an interval in seconds as a script
argument, for example `-- 30`. The default is 15 seconds. The feeder
replaces `machine.json` atomically after a successful Guard call. It leaves
the last file and its modification time in place on failure so the API can
report its age. The script exits with status 1 after three consecutive failures.

The Sentinel feeder needs an enabled Sentinel adapter and the same CLI
and `jq` tools.

```sh
oxidepm start feeders/feed-sentinel.sh --name view-feed-sentinel
```

It publishes `items.json` every 10 seconds by default and uses the same
failure handling as the Guard feeder.

## Reference

See the [View dashboard panels reference](../docs/recipes/view.md) and the
[Run an agent fleet safely](../docs/recipes/agent-fleet.md) walkthrough for a
short command summary and worked example.
