# Web view API

The web adapter serves these read routes. Send the configured access key in
`X-API-Key` and use a `Host` accepted by the listener. This can be the bound
address and port, `localhost` with that port for a loopback listener, or an
entry in `allowed_hosts`. For a browser on a separate origin, configure the
origin in `config.toml` so the browser can read the response.

| Method | Path | HTTP 200 response | Sources |
| --- | --- | --- | --- |
| GET | `/api/lanes` | `{schema, generated_at, lanes, edges, sources}` per the [lane document schema](../schemas/lanes-document.schema.json). | Daemon app status and snapshots, plus runner records in `lanes/`. |
| GET | `/api/machine` | `{status, stale_since, data}` with a sanitized [Guard status object](../schemas/machine.schema.json) or null. | `machine.json` |
| GET | `/api/agents` | `{status, stale_since, data: {slots, resets, holds}}`. Slots and resets follow the [agents source schema](../schemas/agents.schema.json). Holds contain `app`, numeric `id`, `reason`, RFC 3339 or null `until`, and `source: "daemon"`. | `agents.json` and daemon snapshots. |
| GET | `/api/items` | `{status, stale_since, data: {items}}` per the [items response schema](../schemas/items.schema.json). | `items.json` |
| GET | `/api/questions` | `{status, stale_since, data: {questions, skipped}}` per the [questions response schema](../schemas/questions.schema.json). | `questions.jsonl` and `answers.jsonl`. |

## Status and staleness

The lane view requires both daemon reads. The adapter reuses each daemon
status result for up to one second, including the snapshot shared with
`/api/agents`. The lane document reports how many runner files it accepted,
rejected, or redacted keys from. Each lane's `stale_since` is the runner
file's modification time plus `lanes.stale_after_secs` once that threshold
passes. It is null when the file is fresh or absent. The default is 300
seconds. The lane view considers a running lane stuck after 600 seconds of
measured output silence by default. Both lane thresholds accept 30 to 86400
seconds.

The other routes use `status: "ok"` for available data. Once the source
file is older than its `sources.<name>.stale_after_secs` setting,
`stale_since` is the file's modification timestamp in RFC 3339.
The default is 120 seconds, with a range of 10 to 86400 seconds. The four
settings are under `sources.machine`, `sources.agents`, `sources.items`,
and `sources.questions`. The question timestamp comes from the question
log. An answer can change a question's status independently of that
timestamp. Fresh or unavailable data has `stale_since: null`.

Missing, unreadable, or invalid files are reported with HTTP 200.
For machine data the response has `status: "unavailable"` and `data: null`.
For items and questions, the unavailable response has empty arrays and
`skipped: 0` where applicable. An absent answer log is treated as empty.
An answer log that cannot be safely opened or exceeds its size limit makes
the inbox unavailable. For agents, a missing file still gives
`status: "ok"` if the daemon snapshot is available. An invalid or
unreadable agent file gives `status: "unavailable"` and any live holds the
adapter could read. Valid agent file data is available with an empty
`holds` array when the daemon snapshot is unavailable.

## Sentinel items

The Sentinel feeder writes the `result` array of
`oxidepm --json sentinel items`. The API keeps the first 200 valid items
in file order. Each row exposes `id`, `kind`, `severity`, `label`,
`reading`, `state`, `evidence_ids`, `first_seen`, `last_seen`, and an
optional `explanation`. The times are Unix milliseconds. The Sentinel
`value` becomes `reading`, with null for an unknown value. The Sentinel
`feedback` becomes `resolved` or `wrong`, with `open` for absent or null
feedback. Item text is limited to 2 KiB per field. The web adapter reads
the file with its existing access. The feeder runs separately as a user
process and polls every 10 seconds by default.

## Question inbox

The reader considers the newest 200 appended question lines. It counts
malformed or invalid lines from that window and the answer log in
`data.skipped`. Each answer is joined by its question `id`. For duplicate
answers the first valid record wins. The adapter derives the status from
the logs. A question with an answer is `answered`. An unanswered question
is `expired` once `timeout_secs` has elapsed since `asked_at`. A missing
or null timeout leaves an unanswered question `open` indefinitely.
Questions are sorted with open rows first, then newest `asked_at` first
within each group. Ties use append order with the latest record first.

An answered choice includes the cleaned `answer`, `answered_by` and
`answered_at`. An answered approval includes only the answer's actor and
time. Every approval supplies the terminal command in `decide_with`,
using its own ID in `oxidepm approvals approve <id>`. Decide approvals
in a terminal.

Question IDs use up to 128 ASCII characters. They start with a letter or
digit and may also contain `.`, `_`, `:` and `-`. Question text is
limited to 1000 characters, options to the first eight with up to 120
characters each, and `asked_by` and `answered_by` to 64 characters each.
The recommended default is null unless its cleaned text matches a
displayed option. Displayed answers are limited to 500 characters. The
question and item projections remove controls, ANSI sequences, and
bidirectional formatting characters from text.

## Source files

Paths are relative to `$OXIDEPM_HOME/adapters/state/ui-web/sources/`.
The default OxidePM home is `~/.oxidepm`.

| Filename | Writer | Schema |
| --- | --- | --- |
| `lanes/<lane>.json` | Lane runner | [Lane record](../schemas/lane.schema.json) |
| `machine.json` | `feed-guard.sh` from `oxidepm --json guard status` | [Guard status](../schemas/machine.schema.json), version 2 or later |
| `agents.json` | Fleet or a compatible slot and reset publisher | [Agents source](../schemas/agents.schema.json) |
| `items.json` | `feed-sentinel.sh`, with optional explanations from a local explainer | [Sentinel items source](../schemas/items-source.schema.json) |
| `questions.jsonl` | Agents, Ledger, or Fleet | [Question record](../schemas/question-record.schema.json), one object per line. Published status is ignored. |
| `answers.jsonl` | The inbox answer writer | [Answer record](../schemas/answer-record.schema.json), one object per line. The read routes leave this file untouched. |

Source files must be regular files owned by the adapter user, without
group or world write permission. Symbolic links are rejected. Use mode
`0700` for source directories and `0600` for files. Publish complete JSON
files with an atomic rename inside the source directory and append each
JSONL record as one line.

The reader considers the newest 256 eligible lane files. Each standalone
JSON file is limited to 256 KiB. The reader scans up to the last 8 MiB of
the question log, and the answer log must fit within 32 MiB. Both logs
limit individual lines to 32 KiB. JSON is limited to eight levels of
objects or arrays per value. Lane, machine, and agent sources drop keys
containing any of the following strings at any depth. The comparison
ignores ASCII case and control characters in the key.

`password`, `passwd`, `secret`, `token`, `api_key`, `apikey`,
`authorization`, `credential`, `private_key`.

Items and questions expose a fixed list of fields and omit all other keys.
Keep credentials out of source values. Lane, machine, and agent source
text is limited to 2 KiB per value.

## HTTP errors and limits

| Status | Meaning |
| --- | --- |
| 401 | Missing or invalid access key. |
| 403 | Unaccepted Host or preflight Origin, or the daemon refused permission for a lane status request. |
| 405 | The endpoint does not support the requested method. |
| 429 | The lane view exceeded the shared daemon request rate of 20 per second with a burst of 40. Retry after one second. |
| 502 | The daemon returned an unexpected or invalid lane status response. |
| 503 | The server already has 64 requests in flight, or the daemon is unavailable or busy for the lane view. |
| 504 | The request exceeded 30 seconds, or a lane daemon request exceeded its 20-second timeout. |

The adapter's JSON error body has `success: false`, `data: null`,
`error` with a human-readable message, and `code` with the daemon error
code or null. The lane route also propagates other mapped daemon errors,
including `400` for invalid requests and `500` for internal or state
errors. Unsupported methods may return an empty body.
