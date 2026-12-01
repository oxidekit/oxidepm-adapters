# OxidePM web adapter

The web adapter exposes process status and lifecycle controls over HTTP and streams lifecycle events over WebSocket. The listener checks the Host and Origin headers. Supply its configured access key with the `X-API-Key` header for authenticated HTTP routes.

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
- `stale_since` is the time the runner file passed its freshness threshold, calculated from its modification time. It is null for fresh or absent files.

Set these thresholds in the web adapter's `config.toml`. Both settings accept 30 to 86400 seconds. The values below are the defaults.

```toml
[lanes]
stuck_after_secs = 600
stale_after_secs = 300
```
