# Web view API

The web adapter serves these read routes and accepts confirmed owner answers and lifecycle controls.
Send the configured access key in
`X-API-Key` and use a `Host` accepted by the listener. This can be the bound
address and port, `localhost` with that port for a loopback listener, or an
entry in `allowed_hosts`. For a browser on a separate origin, configure the
origin in `config.toml` so the browser can read the response. The adapter
also accepts an HTTP Origin matching the accepted Host for writes and
WebSocket upgrades.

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
`answered_at`. For approvals, any existing answer actor and timestamp are file metadata.
Every approval supplies terminal instructions in the display text
`decide_with`, using its own ID in `oxidepm approvals approve <id>`.
The inbox includes the booleans `allow_text`, `can_answer`, and
`can_accept_default` on every row. Both capabilities are false for
approvals, answered questions, and repeated IDs.

Question IDs use up to 128 ASCII characters. They start with a letter or
digit and may also contain `.`, `_`, `:` and `-`. Question text is
limited to 1000 characters, options to the first eight with up to 120
characters each, and `asked_by` and `answered_by` to 64 characters each.
The recommended default is null unless its cleaned text matches a
displayed option. Displayed answers are limited to 500 characters. The
question and item projections remove controls, ANSI sequences, and
bidirectional formatting characters from text.

### Who can answer

Keep the web access key with the owner. Each inbox POST requires the actual
`X-API-Key` header and an allowed Host. An Origin, if present, must be the
configured origin or the HTTP origin matching that Host.
If present, `X-OXD-Actor` must be a single `human:<label>` claim. A label is
1 to 32 ASCII letters, digits, dots, underscores, or hyphens. The adapter
records `human:web` for every answer. An HTTP actor header is a claim. A
same-UID process with access to the web key can mint a confirmation. Keep
the key and adapter state out of agents' reach. Inbox writes are available only through these HTTP routes.

Mint a confirmation for each authenticated page load, or before submitting
if no live token remains. Keep it in memory and send it as
`X-OXD-Confirm` on the submission. The service holds at most 64 live
confirmations and discards the oldest when full. Each token expires
after 300 seconds and is consumed before the server processes its
submission. Key rotation or a service restart invalidates outstanding
confirmations. These routes send `Cache-Control: no-store`. Keep keys and
confirmations out of request URLs, cookies, and logs.

```http
POST /api/confirm
Host: 127.0.0.1:9615
X-API-Key: <web-key>
```

```json
{"confirm":"4cdad50ac7224367286b231a94fd5a83","expires_in":300}
```

For an open choice, submit a listed option exactly as displayed. When the
source sets `allow_text: true`, the adapter also accepts up to 500 Unicode
characters of nonblank text, removes display controls, and trims whitespace.
An empty list can support text-only answers. The adapter accepts options
when the original list has at most eight distinct, nonblank entries that
fit the 120-character limit and survive display cleanup unchanged.
Unsuitable lists remain visible with answer controls disabled.

```http
POST /api/questions/build-17/answer
Host: 127.0.0.1:9615
X-API-Key: <web-key>
X-OXD-Confirm: 4cdad50ac7224367286b231a94fd5a83
Content-Type: application/json

{"answer":"release"}
```

Send an empty body to `POST /api/questions/<id>/accept-default` with the
same headers and a fresh token. This works only at or after the choice's
recorded deadline, when the original recommendation exactly matches a
selectable option. Expiry alone leaves the question unanswered. Both
submission routes return the same HTTP 200 envelope.

```json
{"success":true,"data":{"id":"build-17","status":"answered","answered_by":"human:web","answered_at":"2026-12-02T12:00:00Z"},"error":null}
```

Use the response's `can_answer` and `can_accept_default` fields to enable
controls and use `allow_text` with `can_answer` for a text field. Refresh
the inbox when a deadline is reached. URL-encode the question ID and show
the API error message as text. Keep one submission in flight and reload
`GET /api/questions` after success, a
failed request, or an uncertain result. Obtain a fresh confirmation before
retrying. Decide approval questions in a terminal with `oxidepm approvals`.
The core approval inbox is authoritative for approval status.

| Status | Code | Meaning |
| --- | --- | --- |
| 400 | `E_INVALID_QUESTION_ID`, `E_INVALID_ANSWER`, `E_INVALID_BODY` | Invalid ID, malformed or disallowed answer, or unexpected or unreadable body. |
| 401 | `E_KEY_REQUIRED` | A valid `X-API-Key` header is required. |
| 403 | `E_HOST_REFUSED`, `E_ORIGIN_REFUSED`, `E_ACTOR_REFUSED` | The request failed the corresponding header check. |
| 403 | `E_CONFIRM_REQUIRED` | Confirmation is missing, invalid, repeated, expired, or already used. |
| 404 | `E_QUESTION_NOT_FOUND` | No matching question in the current 200-line window. |
| 409 | `E_QUESTION_AMBIGUOUS`, `E_QUESTION_OPTIONS_INVALID` | The ID is repeated or the option list is unsuitable. |
| 409 | `E_APPROVAL_TERMINAL` | Use oxidepm approvals in a terminal to decide this request. |
| 409 | `E_ALREADY_ANSWERED`, `E_QUESTION_EXPIRED`, `E_DEFAULT_UNAVAILABLE` | The question has an answer, the manual deadline passed, or the default cannot be accepted. |
| 413 | `E_REQUEST_TOO_LARGE` | The body exceeds 8 KiB. |
| 503 | `E_INBOX_UNAVAILABLE` | The question source is missing or unreadable, or the answer log is unreadable, unsafe, busy, or has an unfinished last line. An absent answer log is treated as empty. |
| 503 | `E_AUDIT_UNAVAILABLE`, `E_CONFIRM_UNAVAILABLE`, `E_BUSY` | Authorization could not be recorded, a token could not be issued, or the service is busy. |
| 504 | `E_TIMEOUT` | The request took too long. Read the inbox before retrying. |
| 507 | `E_INBOX_FULL` | The new line would exceed the answer log's 32 MiB limit. |

The adapter appends and syncs one [answer record](../schemas/answer-record.schema.json)
per question in `$STATE/sources/answers.jsonl`. Here `$STATE` is
`$OXIDEPM_HOME/adapters/state/ui-web`. Records use kind `option`,
`text`, or `default`. The first valid answer wins across the whole log.
The writer locks the answer file while checking and appending. The file
is created with mode `0600` and is append-only. Repair an unfinished last
line before retrying. Publishers append to `questions.jsonl` and use
stable IDs that they never reuse.

The private `$STATE/audit.jsonl` records the fixed route, UTC time,
outcome, and reason code for inbox POSTs, including guard refusals.
The adapter syncs the local authorization before appending and records
the append result afterward. The file is mode `0600` and rotates at
1 MiB to `audit.jsonl.1`. Repair an unfinished audit line to resume
writing. The daemon receives a bounded, best-effort
note and may drop or rate-limit it. Use the local audit for details.

## Controls

Set `controls = true` at the top level of the web adapter's `config.toml`
and restart the adapter to enable the controls. The default is `false`.
Authenticated requests to disabled control routes get the usual HTTP 404.

| Method | Path | Daemon action |
| --- | --- | --- |
| POST | `/api/controls/stop-tree` | Stop the app and its process group, as with `oxidepm stop <id>`. |
| POST | `/api/controls/requeue` | Restart the app by its numeric ID. |

Send a JSON object with an integer `app` from the lane's `id` field and a
boolean `dry_run`. Names, tags, and IDs encoded as strings return HTTP 400.
Each request needs the web access key and an allowed Host. An Origin, if
present, must pass the same check as for question submissions. Requests with
an `X-OXD-Actor` header require a single valid `human:<label>` claim. Other
claims return HTTP 403 with `E_ACTOR_REFUSED`.

1. Send `{"app":42,"dry_run":true}` to the chosen route. The daemon evaluates
   the request through its usual policy and returns the plan without making
   changes. An unknown app ID returns HTTP 404. On success, `data` contains
   the daemon's `type: "dry_run"` response and its `plan`, with `name` and
   the latest sampled `process_count` from the app status. If the daemon
   returns a plan with a policy refusal, the response includes that plan in
   `data` and uses the daemon's error code and matching HTTP status.
2. Review the plan. Mint a token with `POST /api/confirm` and send
   `{"app":42,"dry_run":false}` to the same route with the token in
   `X-OXD-Confirm`. An allowed plan for the same action and app must be
   younger than 120 seconds. A missing or expired plan returns HTTP 409
   with `run the plan first`. An invalid, expired, or spent confirmation
   returns HTTP 403 with `E_CONFIRM_REQUIRED`.

The adapter remembers up to 64 plans and evicts the oldest when full.
Key rotation and restarts clear stored plans. An admitted run consumes its
plan and token, including when the daemon refuses the action. A new attempt
after admission requires a fresh plan and token. The daemon applies its
policy again at execution and returns its usual response in `data` on
success. Only unprotected apps that list `ui-web` under `adapters` are
in scope under the default lifecycle grant.

A confirmation guards against blind or accidental posts. A same-UID
process with the web key can mint one. Keep the key and adapter state
private. The daemon receives the unverified end-user label `web` and
applies its change limit of five requests per minute with a burst of ten.
The daemon checks this limit for previews and runs. Rate-limited calls
return HTTP 429.

The adapter records plans, authorizations, results, and refusals in
`$STATE/audit.jsonl`. Control records contain the fixed action, outcome
and reason, plus the numeric app ID and dry-run flag when the body could
be validated. A run requires a successful local authorization record.
If the audit is unavailable, the request returns HTTP 503 with
`E_AUDIT_UNAVAILABLE`. The adapter also sends best-effort audit notes to
the daemon.

Clients using `/api/processes/:selector/stop` and
`/api/processes/:selector/restart` continue to send their existing
selectors and access key. The two-step flow applies to `/api/controls/`.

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
| `answers.jsonl` | The web adapter | [Answer record](../schemas/answer-record.schema.json), one object per line. The read routes leave this file untouched. |

Source files must be regular files owned by the adapter user, without
group or world write permission. Symbolic links are rejected. Inbox writes also reject hard links. Use mode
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
