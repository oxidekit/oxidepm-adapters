# Ledger

Ledger tracks progress across named roadmaps and records every row change in a
local journal. It runs as an OxidePM service adapter and uses its own state
directory. The manifest declares the protocol's minimum host permission of
`read` with `opted-in` scope. Ledger makes no host requests and subscribes to no
events. It requires filesystem, network and process-spawn restrictions to be
enforced.

## Commands

| Command | Result |
| --- | --- |
| `oxidepm ledger show NAME [--after ID]` | Overall percent and active rows ordered by ID, including completed rows on the current road. |
| `oxidepm ledger add NAME ROW_JSON` | Add a row with a new ID. The first add creates the ledger and its initial road. |
| `oxidepm ledger set NAME ROW_JSON` | Replace the full contents of an existing row with the same ID. |
| `oxidepm ledger undo NAME ID` | Revert the most recent add or set for that row that is still in effect. Undoing an add removes the row. |
| `oxidepm ledger history NAME [--after SEQUENCE]` | Show journal entries in ascending sequence order. |
| `oxidepm ledger verify NAME` | Check the row and decision journals and report the first invalid record. |

The global `--dry-run` flag previews an add, set or undo without writing.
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
  "evidence": [],
  "feeder": null,
  "last_moved": 1796054400000
}'
oxidepm ledger show release
oxidepm ledger verify release
```

See [the row schema](schemas/ledger-row.schema.json) for field types. Names and
row IDs use up to 64 ASCII letters, digits, hyphens or underscores and start
with a letter or digit. Timestamps use Unix milliseconds. Encoded rows are
limited to 64 KiB. The caller supplies update metadata. The `locked`,
`depends_on`, `evidence` and `feeder` fields are stored as metadata.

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
original text and links stay in the journal. Row evidence can refer to a
decision by including a string such as `"decision: 34"` in `evidence`.
`ledger show` prints the reference beneath the row.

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

## Storage

Each ledger lives at `$STATE/ledgers/<name>/`. Its directories and files are
owner-only. A shared or exclusive lock on `ledger.lock` coordinates access.

- [`current.json`](schemas/ledger-current.schema.json) is the atomically replaced
  snapshot. Its final sequence and checksum also let verification detect removed
  tail records.
- [`history.jsonl`](schemas/ledger-history.schema.json) holds compact JSON records
  in order. Each record includes a SHA-256 checksum of its compact `entry` and
  the SHA-256 of the previous complete line, including its line ending.
  An undo appends a record with both row states.
- `decisions.jsonl` uses the same checksums for decision additions and
  supersessions. `decisions.head.json` records the latest sequence and checksum.
- [`roads/1.json`](schemas/ledger-road.schema.json) records the initial road
  version and its finished-row count. The available commands work on this
  initial road.

Ledger reads replay history under the lock. If the journal is ahead of the
snapshot, the next write refreshes the snapshot. A temporary staged line lets a
writer finish an interrupted append when the fragment matches that line.
`verify` reports an incomplete line until the append is recovered.
