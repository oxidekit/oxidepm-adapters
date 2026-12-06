# Ledger

Ledger tracks progress across named roadmaps and records every row change in a
local journal. It runs as an OxidePM service adapter and uses its own state
directory. It requires filesystem, network and process-spawn restrictions to
be enforced.

## Commands

| Command | Result |
| --- | --- |
| `oxidepm ledger show NAME [--after ID]` | Overall percent and active rows ordered by ID, including completed rows on the current road. |
| `oxidepm ledger report NAME [--since D] [--format md\|json]` | Show recent road, row, stage and decision activity with optional operator inputs. |
| `oxidepm ledger stale [NAME] [--after LEDGER/ROW]` | List stale rows across ledgers or in the named ledger. |
| `oxidepm ledger stage request NAME STAGE` | Request a human approval for sign-off on the current rows of a stage. |
| `oxidepm ledger stage sign-off NAME STAGE APPROVAL_ID` | Consume the approved request and append the sign-off to history. |
| `oxidepm ledger proposals [--offset N]` | List agent proposals addressed to Ledger. Human actors only. |
| `oxidepm ledger proposals show APPROVAL_ID` | Validate a proposal and preview the move against the current row. Human actors only. |
| `oxidepm ledger accept APPROVAL_ID` | Apply and consume an approved proposal. Human actors only. |
| `oxidepm ledger road new NAME --reason TEXT [--rows ROWS_JSON]` | Start a new road. Human actors only. |
| `oxidepm ledger road undo NAME` | Undo the latest road creation. Human actors only. |
| `oxidepm ledger add NAME ROW_JSON` | Add a row with a new ID. The first add creates the ledger and its initial road. |
| `oxidepm ledger set NAME ROW_JSON` | Replace the full contents of an existing row with the same ID. |
| `oxidepm ledger undo NAME ID [--evidence LINK_JSON]` | Revert the most recent add or set for that row that is still in effect. Undoing an add removes the row. |
| `oxidepm ledger history NAME [--after SEQUENCE]` | Show journal entries in ascending sequence order. |
| `oxidepm ledger verify NAME` | Check the row and decision journals and report the first invalid record. |

The global `--dry-run` flag previews an add, set, undo or road change without writing.
Use the global `--json` flag for complete row and history data. These results
include `detail_private`. Both `show` and `history` return pages with at most
100 entries. Pass `next_after` to `--after` to continue when a page has more
results. A nonexistent ledger shows zero rows and has an empty history.

For example, a row can be added with the following command.

```sh
oxidepm ledger add release '{
  "id": "build",
  "title": "Build packages",
  "group": "Release",
  "stage": "Build",
  "weight": 4,
  "steps": 5,
  "state": "running",
  "detail_public": "Two packages built",
  "detail_private": "",
  "locked": false,
  "updated_by": "operator",
  "updated_at": 1796054400000,
  "depends_on": [],
  "evidence": [{
    "kind": "gate",
    "ref": "linux-build.json",
    "checksum": "9d0dcae052b3891e0a73fc857358e796add5504f2639f010695c21c25fd1c008"
  }],
  "feeder": null,
  "last_moved": 1796054400000
}'
oxidepm ledger show release
oxidepm ledger verify release
```

See [the row schema](schemas/ledger-row.schema.json) for field types. Names and
row IDs use up to 64 ASCII letters, digits, hyphens or underscores and start
with a letter or digit. Timestamps use Unix milliseconds. Encoded rows are
limited to 64 KiB. The caller supplies update metadata. The `feeder` field
selects an optional source for live counts.

## Rules of the ledger

Only a human actor may create, edit, unlock, or undo a locked row. Ledger
checks the calling actor reported by the daemon. An agent can file a row move
through the approval inbox for a human to act on.

Adding a row with steps already recorded, changing its steps, or moving it
into or out of `done` requires a new structured link in its `evidence` array.
Use a link with `kind` and a `ref` of up to 256 bytes. Copying the row's existing
links into a replacement leaves the evidence for the new move missing.

- A `decision` link uses the decision number as a string, such as
  `{"kind":"decision","ref":"34"}`. The number must exist in the same ledger.
  If supplied, the SHA-256 checksum must match the compact JSON of the
  original decision object in its journal entry.
- A `commit`, `gate`, or `manifest` link requires the caller's SHA-256 checksum
  as 64 hex digits. Ledger's filesystem grant covers its own state directory.
  It stores these references with the status `unverified: outside the grant`.
  Compute the checksum from the evidence on the calling side before sending
  the link.

Ledger sets each structured link's verification status. `show` displays the
status in text and JSON. Earlier string links remain readable as part of
existing rows and history. A new move requires a structured link.

When an undo changes progress, supply the link with `--evidence LINK_JSON`.
Ledger records that link on the undo entry and restores the previous row
contents. Use `oxidepm --json ledger history NAME` to see the full undo link
and its checksum.

A row is stale after seven days without a step or state change. Set
`stale_after_days` on the row to a positive number of days to override the
default. New rows and older history use the recorded `last_moved` timestamp
or fall back to `updated_at`. Ledger timestamps subsequent step and state
changes, including those made by undo. Edits to other fields leave progress
age intact.

`show` marks stale rows on its current page with `[stale]` and reports the
same rows in the JSON `stale_rows` array. `oxidepm --json ledger stale`
returns up to 100 items ordered by ledger and row ID. Each item includes the
ledger name, row ID, last movement timestamp in Unix milliseconds, and
threshold in days. Pass `next_after` to `--after` to fetch the next page.

### Agent proposals

An agent sends `approval.request` over `agent.sock` with kind `ledger.move`,
handler `ledger`, subject `NAME/ROW_ID`, and a one-line purpose. The payload
is compact JSON of at most 1,024 characters. The [proposal schema](schemas/ledger-proposal.schema.json)
requires both IDs, a `move` with `state` or `step` or both, and an `evidence`
array. The move uses the existing row states and a step from 0 through 10.
Ledger appends new links and checks their verification itself. The evidence
rule above applies to the row as it stands when a human accepts.

For example, send progress for the existing `build` row in the `release`
ledger. Set `OXIDEPM_AGENT_SOCKET` to the agent socket available to the caller.

```sh
checksum=$(sha256sum linux-build.json)
checksum=${checksum%% *}
payload=$(jq -cn --arg checksum "$checksum" '{
  ledger: "release",
  row: "build",
  move: {state: "running", step: 2},
  evidence: [{kind: "gate", ref: "linux-build.json", checksum: $checksum}]
}')
python3 - "$payload" <<'PY'
import json
import os
import socket
import sys

request = {
    "protocol": 2,
    "request_id": "build-progress",
    "actor": "ai:builder",
    "request": {
        "type": "approval.request",
        "kind": "ledger.move",
        "handler": "ledger",
        "subject": "release/build",
        "purpose": "Record the completed package build",
        "payload": sys.argv[1],
    },
}
with socket.socket(socket.AF_UNIX) as agent:
    agent.settimeout(5)
    agent.connect(os.environ["OXIDEPM_AGENT_SOCKET"])
    agent.sendall((json.dumps(request) + "\n").encode())
    with agent.makefile("rb") as reply:
        response = json.loads(reply.readline())["response"]
if response["type"] != "approval":
    sys.exit(json.dumps(response))
print(response["approval"]["id"])
PY
```

A human lists proposals, previews the requested move and any current row
refusal, approves it in a terminal, then accepts it.

```sh
oxidepm ledger proposals
oxidepm ledger proposals show APPROVAL_ID
oxidepm approvals approve APPROVAL_ID
oxidepm ledger accept APPROVAL_ID
```

Use the global `--json` flag for structured results. The list shows the ID,
state, subject, requester, and expiry. When `next_offset` contains a number, pass
it as `--offset N` for the next page.

Ledger checks the approved payload digest and subject, takes the ledger lock,
checks the current row, writes the move and its history, and then consumes the
approval. The proposal history records the requester, human decider, and
approval ID. It accompanies the existing row journal so older readers can
still verify the row history. In JSON history, `proposal_records` includes the
proposal records for the current page. Each one identifies its row record by
the SHA-256 of the journal line, including its trailing newline.

If consumption fails after the write, `accept` reports that the move was
recorded, prints a warning, and exits with status 1. Run `accept` again with the same ID to finish
consuming an approval that is still approved. The recorded ID prevents another
row write. Once the approval is consumed, a repeat reports that the proposal
was already applied.

These commands require a daemon with addressed approvals (0.5.0-rc.4 or
newer). Ledger's existing `read` and `opted-in` host grant covers
`approval.list`, `approval.show`, and `approval.consume`. The daemon keeps
the Ledger verb unavailable on the agent socket.

### Stage sign-off

An operator requests sign-off for an existing stage. The request includes a
SHA-256 digest covering the ledger name, road version, stage name, and its
current rows in row ID order. A change to those rows requires a fresh request.

```sh
oxidepm ledger stage request release Build
oxidepm approvals approve APPROVAL_ID
oxidepm ledger stage sign-off release Build APPROVAL_ID
```

The approval command prompts for confirmation in a terminal. Use
`oxidepm approvals deny APPROVAL_ID` to refuse the request. Ledger requires
a human caller and a matching approval for sign-off. It consumes the approval
once and records the stage, approval ID, digest, and approving actor in
history. Both stage commands require a live invocation.

If a sign-off is interrupted during consumption or recording, check ledger
history and the approval state before retrying. A consumed approval with no
sign-off record requires a new approval.

### Approval host permission

Enable Ledger with `oxidepm adapter enable ledger --accept FINGERPRINT` after
checking the manifest with `oxidepm adapter info ledger`. The `read` host
level with `opted-in` scope is the minimum grant and includes the daemon's
safe read requests and its own-request approval operations. Ledger uses
`approval.request` to create a stage request and `approval.consume` to
claim it under the adapter's identity after a human approves it. The adapter
has no grant to decide requests or manage app processes. It subscribes to
no events.

## Decisions and brief lint

Decision numbers belong to a named ledger. `decision add` assigns the next
number after the largest number in that ledger. Supply a date such as
`2026-11-26` and the decision text. Repeat `--link LINK` to attach references.
A new decision is active unless it has one or more `--removed TERM` options.
Each term is a word, phrase or ID to check and is stored in the decision's
links as `removed: TERM`.

| Command | Result |
| --- | --- |
| `oxidepm ledger decision add NAME DATE TEXT [--link LINK]... [--removed TERM]...` | Append a decision. |
| `oxidepm ledger decision list NAME [--after NUMBER]` | List decisions in number order. |
| `oxidepm ledger decision show NAME NUMBER` | Show the full text, links, status and any successor. |
| `oxidepm ledger decision supersede NAME NUMBER SUCCESSOR` | Append a record pointing to an existing current decision in the same ledger. |
| `oxidepm ledger decision import NAME [--] MARKDOWN_TEXT` | Import numbered Markdown decisions. |
| `oxidepm ledger lint NAME --decisions [--after NUMBER] [--] BRIEF_TEXT` | Report the number and text of each matching removed decision. |

To revise a decision, add its successor and supersede the original. The
original text and links stay in the journal. `ledger show` prints each row's
decision references beneath it.

Pass the full Markdown or brief as one quoted argument. To read a file in
the calling shell, use command substitution.

```sh
oxidepm ledger decision import release -- "$(cat decisions.md)"
oxidepm ledger decision add release 2026-11-26 'Retire the legacy runner' --removed legacy-runner
oxidepm ledger lint release --decisions -- "$(cat brief.md)"
```

An import accepts single-line list items such as `29. Keep the package index.`
and table rows such as
`` | 34 | 2026-11-26 | Remove `legacy-runner` from builds. | removed | ``
(the backticks around the term are part of the Markdown).
Numbered list items are active and undated. Table rows may be active, removed
or superseded. Imported superseded rows have no successor information.
In removed table rows, single-backtick spans mark the terms to check. A
removed row with no such spans uses its full text as one phrase. Import
preserves numbers, skips identical entries, and refuses conflicting contents
for a number. A repeat import of the same Markdown adds zero decisions.

Lint ignores case and matches whole words and phrases. Letters, digits,
hyphens and underscores count as part of a word. A superseded decision
no longer produces findings. Lint exits with code 1 when it finds a removed
term and 0 when it finds none. It reads the decision journal without writing
state. Decision lists and lint results support `--json` and include
`next_after` when there are more results. The global `--dry-run` flag previews
decision additions, imports and supersessions without writing. Encoded
decisions are limited to 16 KiB.

## Roads

A road is one drawing of the roadmap. `road new` ends the current road and
starts the next one in a single history record. Only a human actor may start
or undo a road, and the record names that approver.

- Finished (`done`) rows are folded into the completed count and leave the
  active rows. Their full contents stay in the record as the archive.
- With `--rows ROWS_JSON` (a JSON array of rows) the new road's open rows are
  exactly those rows. Without it the open and running rows carry over
  unchanged. A new row follows the evidence rule: starting with steps already
  recorded needs a structured evidence link, and no row may start `done`.
  A dependency on a folded finished row is dropped. A dependency on any other
  row outside the new road is refused.
- `--reason` is required text of up to 1024 bytes. The record stores the
  percentage before and after, the reason and the approver. `show` prints the
  latest jump and reports it as `road_jump` in JSON; the full record is in
  `history`. A redraw can lower the percentage, and the record says so.
- `road undo` appends a record that restores the previous road and its
  percentage. It works only while the road creation is the last record in the
  history, so no later change is lost, and only once. Row undo does not reach
  back across a road boundary.

The example in [`examples/ledger/`](../examples/ledger/) reproduces a redraw from
71% to 43%.

Rows may list other row IDs in `depends_on`. A change that makes the links form
a cycle, including a row that depends on itself, is refused. A stage cannot
close while a row in it depends on a row that is not `done`, or on a row that
does not exist: `stage request` and `stage sign-off` refuse and consume no
approval. A dependency on an ID that does not exist yet is accepted when the
row is added.

## Progress

Every finished row contributes one unit to both the numerator and denominator.
This includes rows marked `done` on the current road and rows carried forward
from earlier roads. Each open or running row contributes its weight to the
denominator and `weight × steps / 10` to the numerator.

```text
100 × (finished rows + sum of weighted steps / 10)
    / (finished rows + sum of open and running row weights)
```

Ledger rounds to the nearest whole percent, clamps the result to 0–100, and
reports 0% for an empty roadmap.

- A roadmap with two finished rows and one running row with weight 2 at 5 steps
  is `(2 + 2 × 5/10) / (2 + 2) = 3/4`, or **75%**.
- A roadmap with three finished rows and one running row with weight 4 at 5 steps
  is `(3 + 4 × 5/10) / (3 + 4) = 5/7`, or **71%**. A redraw adds work with
  weight 5 at 0 steps and work with weight 2 at 5 steps. The numerator grows by
  1 and the denominator by 7. The new value is `6/14`, or **43%**. The
  original rows retain all their progress.

## Live feeders

A row's `feeder` field names a feeder within its ledger. Define one with
`oxidepm ledger feeder set NAME FEEDER_ID SPEC_JSON` and remove one with
`oxidepm ledger feeder remove NAME FEEDER_ID`. Both commands require a human
actor and support `--dry-run`. Use `oxidepm ledger feeder list NAME` to see
the configured IDs and kinds, or add the global `--json` flag to see their
full definitions. Feeder IDs use the same rules as row IDs. A ledger can
hold up to 32 definitions, with a combined limit of 192 KiB.

A file feeder reads UTF-8 JSON from a drop box at
`<OXIDEPM_HOME>/adapters/state/ledger/feeds/`. Give the file a plain name
of 1–64 ASCII letters, digits, dots, underscores or hyphens, with the first
character other than a dot. The directory must be private. Files must be
regular, owned by the daemon user, and have permissions of 0600 or stricter.
The drop box rejects symlinks and hard-linked files. The limit is 64 KiB. Use JSON pointers for `done` and `total`. Both values
must be unsigned integers with `done <= total <= 1000000000`. Age comes
from the file's modification time.

```sh
oxidepm ledger feeder set release build-progress \
  '{"kind":"file","file":"build-progress.json","done":"/done","total":"/total","max_age_secs":600}'
```

Run a script like this from your build or timer with the numbers as
arguments. It writes the new document and renames it into place.

```sh
#!/bin/sh
set -eu
umask 077
feeds="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/ledger/feeds"
mkdir -p -- "$feeds"
staged=$(mktemp "$feeds/.build-progress.XXXXXX")
trap 'rm -f -- "$staged"' EXIT
printf '{"done":%d,"total":%d}\n' "$1" "$2" > "$staged"
mv -fT -- "$staged" "$feeds/build-progress.json"
```

A status feeder counts how many of a list of distinct, exact app names are
`running` in a fresh daemon status snapshot. The total is the length of
the list. A missing app counts toward the total and marks the reading
stale with `app_missing`. Status feeders share one snapshot per call under
Ledger's read grant.

```sh
oxidepm ledger feeder set release workers \
  '{"kind":"status","apps":["worker-1","worker-2"],"count":"running","max_age_secs":120}'
```

Both kinds take a `max_age_secs` from 10 to 86400. Status is sampled at
read time. `show` and `export` share a five-second budget per call and read
at most the first 16 distinct configured feeders in the selected rows.
Use `--after` with a row ID to refresh later rows. Feeder readings are temporary.
A feeder shows a number. Only row commands move dots.

In `show` JSON, `live` contains `done`, `total`, `at` (Unix milliseconds),
`stale`, and `reason`. The timestamp is the file's modification time or
the time of the status reply for readings with counts. A reading without
counts uses the refresh time and null counts. Rows without a feeder or
beyond the refresh limit have null `live`.

## Morning report

Run `oxidepm ledger report NAME` for Markdown or add `--format json` for
structured data. The window defaults to 24 hours. Use `--since 6h` or
`--since 3d` to change it. The range is 1 hour through 30 days.

- **Road** shows current progress, progress immediately before the window
  opens, and each redraw or undo in the window with its before and after
  percentages and reason.
- **Moved rows** lists changes to steps or state in journal order with their
  public evidence kinds. Only short, allowed commit and decision references
  appear. Progress-bearing rows added or removed through row commands also
  appear.
- **Stage closes** lists stage names and times from sign-offs.
- **Decisions** shows the number and first 200 characters of each decision
  added or superseded during the window.
- **Stale rows** uses the same movement clock and stale thresholds as
  `ledger stale`.
- **Sentinel**, **Artifacts**, and **Questions** use the operator's files
  described below. Stale rows and these inputs still appear on a quiet day.

New row, road, stage and decision events have UTC timestamps. The adapter
stores each timestamp in a companion record named for the journal entry's
checksum. The row and decision journals keep their original format. Ledger
uses the clocks stored for older moves and redraws, and uses journal order
when dated entries can place an undated event. Events placed by order can
have an unknown exact time. If an undated change could be on either side of
the window's start, opening progress is unknown and the report gives the
reason. Time fields in the report JSON use Unix milliseconds.

Put the optional files under `feeds/report/` in the Ledger state directory.
Use plain files owned by the daemon user, with mode 0600 or stricter. Each
file holds up to 64 KiB of UTF-8 JSON. A missing file is shown as
`not provided`. A modification time outside the window is shown as
`stale_input`. A file that fails the permission, size or format checks is
shown as `invalid_input`.

| File | Content |
| --- | --- |
| `sentinel-items.json` | The result of `oxidepm --json sentinel items`. Ledger counts warning and critical items and open, resolved and wrong items. It shows up to 10 IDs made of ASCII letters, digits, dots, underscores, colons or hyphens, with at most 64 characters each. |
| `artifacts.json` | Nonnegative counts, for example `{"added":2,"quarantined":1,"verify_mismatches":0}`. |
| `questions.json` | Open questions and their defaults, for example `{"open":[{"id":"release.1","text":"Keep the package check?","default":"yes"}]}`. All three fields are text. |

The report labels these sections as operator-supplied and limits question
fields to 120 visible characters. Markdown escapes text for display. Long
lists show how many entries were omitted. The adapter keeps the report local
to the invoking command. A person's script can optionally pass the result to
an explainer to produce a separate summary.

See [the morning report script](../examples/ledger/morning-report.sh) for
an example that refreshes the files and prints the report. Run it from the
bound artifact root with the Ledger state directory, ledger name, artifact
root name and a private questions JSON file. It counts manifest rows created
in the last 24 hours, files currently in quarantine, and mismatches across
the verification pages checked during the run. The script follows each
advancing verification cursor, up to 100 pages. If verification fails,
returns no usable cursor before completion, or reaches the page limit
without completing, the refresh stops and keeps the previous feed files.

## Exports

```sh
oxidepm ledger export NAME --format json
oxidepm ledger export NAME --format md --stage Build
oxidepm ledger export NAME --format chat --colour emoji
oxidepm ledger export NAME --format bar
```

- `json` provides the versioned [export schema](schemas/ledger-export.schema.json)
  for programs and feeds. The CLI prints compact JSON on one line. If a single
  row needs more than one stdout message, the CLI uses multiple JSON lines.
  If a single field is too wide for that relay, use
  `oxidepm --json ledger export NAME --format json` and read `result`.
- `md` makes a Markdown table for a report. It includes the latest road jump
  and marks stale rows.
- `chat` gives one plain-text line per row, with ten progress dots.
  `--colour emoji` uses green for finished steps on done rows, yellow for
  other finished steps, and white for remaining steps.
- `bar` emits one widget JSON object with `text`, `tooltip`, `class`, and
  `percentage`. The class is `idle` with no rows, `crit` for a drop of at least
  ten percentage points in the latest road jump less than 24 hours ago,
  `warn` if any row is stale, or `ok`.

All formats order rows by stage and then by row ID. `--stage STAGE` selects an
exact stage name. The overall percent, latest jump, and widget class describe
the whole ledger. Markdown, chat, and the widget tooltip show up to 60 rows
and use `+N more rows` when space runs out. The tooltip fits in 1024 characters.
These previews escape controls and shorten titles and public details to 100
and 300 characters, including the ellipsis.

A JSON page holds up to 100 rows and at most 192 KiB. The CLI can use smaller
pages to fit the relay. If `next_after` is a row ID, pass it as `--after ROW_ID`
with the same stage selection. A null cursor marks the last page. Use a ledger
that stays unchanged for the duration of a full scan. With any format, the
global `--json` flag puts the public JSON page in `result`.

### Public fields

- A page contains `schema_version` (1), `name`, `generated_at` (Unix
  milliseconds), `road_version`, `percent`, `finished_rows`, `road_jump`,
  `rows`, and `next_after`.
- A road jump contains `before_percent`, `after_percent`, `reason`, and `at`
  (Unix milliseconds). With no jump, `road_jump` is null.
- Each row contains `id`, `title`, `group`, `stage`, `state`, `steps`,
  `weight`, `depends_on` (row IDs), `detail_public`, `stale`, `evidence`, and
  `live`. In JSON, public text fields retain their stored values. A stale row
  has `since_days` (whole days since movement) and `after_days` (the threshold).
  Other rows have a null `stale`. `live` contains `done`, `total`, `stale`,
  and `reason` from a feeder reading, or is null when no feeder was refreshed.
- Evidence contains `kind` and `ref`. A commit or decision reference is kept
  if it is 1–64 characters from `A–Z`, `a–z`, `0–9`, `.`, `_`, `:`, or `-`.
  Every other structured evidence reference is null.

Exports omit `detail_private`, `locked`, `updated_by`, raw row timestamps
and stale settings, feeder IDs, file names, app names and reading timestamps,
legacy evidence strings, evidence checksums and verification status, gate and
manifest references, road approvers, and the
ledger's archived rows and history.

### Command widget

For Waybar, add `custom/ledger` to a module list such as `modules-right` and
merge this module into your configuration. [Waybar custom module](https://github.com/Alexays/Waybar/blob/master/man/waybar-custom.5.scd)

```json
{
  "custom/ledger": {
    "exec": "oxidepm ledger export NAME --format bar",
    "return-type": "json",
    "escape": true,
    "interval": 60
  }
}
```

In the native Omarchy bar, add this object to a `bar.layout` array such as
`bar.layout.right` in `~/.config/omarchy/shell.json`. [Omarchy command widgets](https://github.com/omacom/omarchy/blob/quattro/shell/plugins/bar/README.md)

```json
{
  "id": "ledger",
  "type": "command",
  "exec": "oxidepm ledger export NAME --format bar",
  "interval": 60
}
```

A [systemd user timer](examples/export-timer.md) can publish a JSON page for
the web view.

## Storage

Each ledger lives at `$STATE/ledgers/<name>/`. Its directories and files are
owner-only. A shared or exclusive lock on `ledger.lock` coordinates access.

- [`current.json`](schemas/ledger-current.schema.json) is the atomically replaced
  snapshot. Its final sequence and checksum also let verification detect removed
  tail records.
- [`history.jsonl`](schemas/ledger-history.schema.json) holds compact JSON records
  in order. Each record includes a SHA-256 checksum of its compact `entry` and
  the SHA-256 of the previous complete line, including its line ending.
  An undo appends a record with both row states. A road record holds the archived rows, the new rows, both percentages, the reason and the approver. Stage sign-off records share
  the same sequence and checksum chain.
- `feeders.json` stores feeder definitions and is atomically replaced by the
  feeder commands.
- `decisions.jsonl` uses the same checksums for decision additions and
  supersessions. `decisions.head.json` records the latest sequence and checksum.
- [`roads/1.json`](schemas/ledger-road.schema.json) records the initial road
  version and its finished-row count. Later roads, with their archived rows,
  are held in the history records, which are the source of truth.

Ledger reads replay history under the lock. If the journal is ahead of the
snapshot, the next write refreshes the snapshot. A temporary staged line lets a
writer finish an interrupted append when the fragment matches that line.
`verify` reports an incomplete line until the append is recovered.

## Reference

See the [Ledger reference](../docs/recipes/ledger.md) and the
[Run an agent fleet safely](../docs/recipes/agent-fleet.md) walkthrough for a
short command summary and worked example.
