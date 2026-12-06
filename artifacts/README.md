# Artifacts

Artifacts records file hashes and metadata in named manifests. It also keeps
a list of paths that must not be deleted. It runs as an OxidePM tool adapter
on Linux.

## What this grant allows

`oxidepm adapter enable artifacts` asks for the following, and nothing else:

| Grant | Value | Used for |
| --- | --- | --- |
| fs read | the directory a command is run from, and the adapter state directory | hashing artifact files, checking run results and resolving paths for `protect check` |
| fs write | the adapter state directory and the directory a command is started from | manifests, judgements, protected paths and their histories, and quarantine and restore |
| network | none | the sandbox must enforce this |
| spawn | none | the sandbox must enforce this |
| host | read, opted-in apps only | ask for and use approval to remove a protection rule or apply a prune plan |

The grant allows writes inside the directory a command is started from, which
is used only to create and fill `.oxidepm-quarantine` there and to move files
back. Nothing is unlinked. The sandbox must enforce the network, read, write
and spawn limits, or the adapter does not start.

## Protected paths commands

| Command | Result |
| --- | --- |
| `oxidepm artifacts protect add PATTERN --reason TEXT [--owner NAME]` | Protect a path or a glob. Human actors only. `--dry-run` previews it. |
| `oxidepm artifacts protect list` | Show the rules. |
| `oxidepm artifacts protect check [--] PATH...` | Say whether each path is protected. Exit code 0 when none is, 3 when at least one is, 1 on an error, 2 on a usage error. |
| `oxidepm artifacts protect export` | Print the rules as TOML text. |
| `oxidepm artifacts protect verify` | Replay the history and check the stored list against it. |
| `oxidepm artifacts protect remove-request ID` | Ask for a human approval to remove a rule. Human actors only. |
| `oxidepm artifacts protect remove ID APPROVAL_ID` | Remove a rule with an approved request. Human actors only. |

Use the global `--json` flag for complete results.

## The list

A rule has an id (`r-` and eight hex digits taken from the pattern), a pattern,
a one-line reason of at most 256 bytes, an owner of at most 32 letters, digits,
dots, hyphens or underscores, and the time it was added. The list holds at most
512 rules.

A pattern is either an absolute path or a glob. It starts with `/`, is at most
1024 bytes long, and is stored with `.`, `..`, repeated and trailing slashes
cleaned away. A glob may use `*`, `**` and `?`. Braces, brackets and
backslashes are refused. `*` and `?` do not cross a `/`. A pattern with no fixed
path component, such as `/` or `/**`, is refused as too broad.

A rule protects the path it names and everything below it. Paths are compared by
whole components, so `/a/b` does not cover `/a/bc`. A glob protects every path
that it matches and everything below those.

Before a path is judged, it is made absolute against the directory the command
runs from. Then every symbolic link is followed, including links that point at
a path that does not exist yet. Parts of the path that do not exist are added
as written, and `..` is applied in text after the last existing part. The path
is judged both as resolved and as given, and it is protected if either
matches. A rule that names a path is also compared under the real path it
leads to. A symlink in an unprotected directory that points into a protected
one is protected. A link loop or an unreadable part is reported as "could not
be fully resolved", and the path is judged as far as it was resolved.

Hard links are not detected. A second hard link to a protected file, placed
outside every rule, is not protected.

## Storage

The state directory holds `protected/history.jsonl`, a record of every add and
remove chained by checksum, and `protected/protected.toml`, a copy of the list
the history produces. All reads replay the history and refuse to answer when the
copy differs, so editing the list by hand does not free a path. `protect verify`
names the first damaged history line, or says that the copy was edited. An
interrupted write is completed by the next command. The files are private to
their owner and are not opened through symbolic links.

`protect export` prints the same text as `protected.toml`. Other programs can
read the list from that text.

## Who may change the list

Only a human actor may add a rule, request a removal or remove a rule. The
daemon reports the actor of every call, and the verbs are of the caution tier,
so the agent socket is refused before the adapter runs. The adapter checks the
actor again.

Removal always needs a person to approve it:

```sh
oxidepm artifacts protect remove-request r-1a2b3c4d
oxidepm approvals approve APPROVAL_ID
oxidepm artifacts protect remove r-1a2b3c4d APPROVAL_ID
```

The request is bound to the rule by a SHA-256 digest of its stored form. The
approval can be used once, only by this adapter, and only for that rule. A
removal without an approval id is refused. The history records the actor, the
approval id, the digest and who approved. If the adapter stops after the approval
is used and before the removal is recorded, ask for a new approval.

## Limits of the protection

The list is a policy, not a wall. It tells a program that cooperates whether a
path may be deleted. It does not stop a process of the same user from deleting
the files or the state directory itself.

A rule does not protect the parents of its path: deleting a directory that holds
a protected path is for the caller to refuse, for example by checking that
directory too. Add a rule for the parent if it must stay.

## Roots

From the directory you want to bind, run `oxidepm artifacts root add NAME`.
This requires a human actor. A name starts with an ASCII letter or digit and
has up to 64 ASCII letters, digits, hyphens or underscores. The adapter stores
the canonical directory in `manifests/roots.json`. Each name and directory can
be bound once, and there can be up to 32 roots. Run `oxidepm artifacts root list`
from any permitted working directory to see them.

Run manifest commands from the named root or a directory below it. File
arguments are relative to the current working directory. The manifest stores
paths relative to the root. Paths must be UTF-8 and at most 1024 bytes, with
no absolute paths, empty components or `..`. A `.` component is ignored.
Use `--` before a filename that starts with a hyphen.

The filesystem grant covers files under the working directory. Run `verify`
from the root to read files throughout it. A call from a subdirectory can
inspect the manifest and hash files within that subdirectory. Verification
reports rows elsewhere in the root as `unreadable`.

## The manifest

| Command | Result |
| --- | --- |
| `oxidepm artifacts add --root NAME PATH...` | Hash regular files and record their metadata. Use `--update` to record changed bytes. |
| `oxidepm artifacts list --root NAME [--lane L] [--class C] [--kind K] [--after PATH]` | List up to 100 matching rows in path order. Pass the returned root-relative cursor as `--after` to continue. |
| `oxidepm artifacts show --root NAME PATH` | Show one manifest row. |
| `oxidepm artifacts remove --root NAME PATH` | Remove one row and record the removal in history. The file stays in place. |
| `oxidepm artifacts head --root NAME` | Show the chain head, its record count, and the JSON for a ledger evidence link. |
| `oxidepm artifacts verify --root NAME [--lane L] [--after PATH] [--budget-secs N]` | Check history, then verify files in path order. |

Use the global `--json` flag for structured results. Use `--dry-run` to preview
a root binding, an add, an update or a removal.

An add accepts up to 64 files and hashes up to 16 GiB per call. If the call
reaches the byte limit, it records the completed files and gives the first
unprocessed argument in `next_path`. Start the next call with that argument.
Individual files larger than 16 GiB exceed the limit. Directories, symbolic
links and special files are refused. A file that changes while being hashed
is refused.

Each row holds the path, SHA-256, size, creation time in milliseconds since
the Unix epoch, kind, lane, retention class, proof class, an explicit
protection mark and an optional note. Set these with the following add options.

| Option | Values |
| --- | --- |
| `--kind` | `log`, `build`, `package`, `evidence`, `report` or `other` (default). |
| `--lane` | Up to 64 letters, digits, dots, hyphens or underscores (default `default`). |
| `--class` | Up to 32 letters, digits, dots, hyphens or underscores (default `default`). |
| `--proof` | `bot-proven`, `compiled` (default), `unit`, `integration`, `container`, `player-seen` or `owner-seen`. A human actor is required for the last two. |
| `--protected` | Mark the row as protected. |
| `--note` | A single line of up to 120 bytes without control characters. |

Adding the same path with the same SHA-256 leaves its row as it is. An update
keeps the row's original creation time and any explicit protection mark.

A root holds up to 20,000 rows. Its history is a hash-chained journal in
`manifests/NAME/manifest.jsonl` with a saved head that detects a missing tail. The journal also follows the
sandbox file size limit.
`head` prints the hash of the last record, or the SHA-256 of empty input for a
new manifest. For a ledger entry, use the displayed JSON as its manifest
evidence link.

## What verify proves

A match means the bytes read at the time of verification matched the recorded
SHA-256. Authorship and correctness require separate evidence. Verification checks the history first and reports the
first damaged or missing record. It reports file problems as `missing`,
`not_regular`, `size_changed`, `hash_changed` or `unreadable`.

The file-checking budget defaults to 120 seconds and can be set to 0 through
240 seconds. If the budget or result size limit stops the check, `next_after`
is the root-relative cursor for the next call. Keep the same filters and pass
that cursor as `--after`. If no cursor is available, repeat the same range.
Counts are for the current call. The exit code is 0 when the selected range
has been fully checked and matches, 4 on a mismatch or damaged chain, 2 on a
usage error, and 1 on a read error or an incomplete check without a mismatch.

## Retention and quarantine

| Command | Result |
| --- | --- |
| `oxidepm artifacts retention set CLASS --min-age-days N [--keep-last K] [--kind K] --root NAME` | Add or replace a policy for a retention class. |
| `oxidepm artifacts retention list --root NAME` | Show the root's rules. |
| `oxidepm artifacts retention remove CLASS --root NAME` | Remove a retention rule. |
| `oxidepm artifacts prune --root NAME` | Preview candidates, sizes, ages, the rule for each path, and per-class and overall totals. |
| `oxidepm artifacts prune plan --root NAME` | Save the candidate list and print its plan ID. |
| `oxidepm artifacts prune request PLAN_ID --root NAME` | Request approval for the saved plan. |
| `oxidepm artifacts prune apply PLAN_ID APPROVAL_ID --root NAME` | Move eligible files to quarantine after consuming an approval. Use `--dry-run` to recheck the plan without consuming its approval or moving any files. |
| `oxidepm artifacts quarantine list --root NAME` | Show files recorded as still in quarantine by plan, with counts, bytes, and the age of the oldest move in each plan. |
| `oxidepm artifacts restore PLAN_ID [PATH] --root NAME` | Restore all remaining files from that plan or a single root-relative path. |

A root can have up to 32 rules. The age limit ranges from 1 to 3650 days and is
measured from the row's creation time. `--keep-last` ranges from 0 to 1000 and
defaults to 0. The newest K rows of the class always stay, regardless of kind.
When the kind filter is given, only rows of that kind can be moved. Explicitly
protected rows, paths covered by the protected paths list, and rows with
`player-seen` or `owner-seen` proof always stay.

Retention commands, approval requests, apply and restore require a human
actor. A preview or plan from a subdirectory covers the files beneath it.
Run apply and restore from the bound root on a local filesystem. Approve a plan with
`oxidepm approvals approve APPROVAL_ID`. An approval covers one use and binds
the SHA-256 of the saved plan file. Plans expire after seven days. A plan can
hold up to 5,000 entries and must fit within the command's result size limit.

If any entry becomes protected, apply refuses the entire plan. It rechecks
the kind of file, its device and inode, link count, size, modification time
and SHA-256 before moving it. Apply reports stale and missing entries. Both
directions use a same-filesystem atomic rename with overwrite protection.
Restore verifies the quarantined bytes against the recorded SHA-256, skips
occupied destinations, and restores the original manifest metadata.

Quarantined files retain their relative paths under
`.oxidepm-quarantine/PLAN_ID/`. Quarantine uses the same disk space as the
original files. Space is reclaimed only when a person removes the
quarantined files by hand.

## Run result files

A runner writes a UTF-8 JSON file that follows
[the run result schema](schemas/run-result.schema.json). The file can be at most
256 KiB. It contains these fields.

| Field | Value |
| --- | --- |
| `schema` | The integer `1`. |
| `suite` | 1 to 64 ASCII letters, digits, dots, hyphens or underscores. |
| `started`, `finished` | Unix milliseconds. `finished` must be at least `started`. |
| `exit_code` | The runner's signed 32-bit exit status. |
| `tests` | Nonnegative integers `total`, `passed`, `failed`, `errors` and `skipped`. The four outcome counts must sum to `total`. |
| `results_file` | Optional path to the per-test results file, relative to the working directory. The path follows the manifest path rules. |
| `survivors` | Optional nonnegative count of surviving processes. |
| `proof_class` | The class claimed by the runner. Use `bot-proven`, `compiled`, `unit`, `integration` or `container`. |
| `notes` | Optional single line without control characters. |

Omit optional fields whose values are unknown. Extra fields are refused.

## Judge commands

| Command | Result |
| --- | --- |
| `oxidepm artifacts judge RESULT.json --rules judge.toml [--root NAME] [--dry-run]` | Compare a run with its rules. Live invocations record the verdict. |
| `oxidepm artifacts judge history [--suite S] [--after N]` | Check the chain and show up to 100 records in sequence order. Continue with the returned `next_after` when present. |
| `oxidepm artifacts judge verify` | Check the record checksums, sequence, links and saved head. |

Judging exits 0 for pass, 1 for fail, 5 for inconclusive and 2 for a usage error.
Result and rules paths are relative to the working directory. The judge opens
regular files beneath that directory and refuses symbolic links. Live
invocations require a human actor. The daemon refuses the artifacts verb on
the agent socket.

Save the plain verdict JSON for another program with
`oxidepm artifacts judge run-result.json --rules judge.toml > judge-result.json`.
With the global `--json` flag, the verdict is under `result` in OxidePM's
response envelope.

The verdict has `verdict`, `reasons`, `proof_class`, `evidence_ids` and
`judgement_sha256`. Each reason has a stable `code` and fixed `text`. A live
verdict with a saved record gives its sequence in `evidence_ids` and its
record checksum in `judgement_sha256`. Use that checksum in a ledger
evidence object with `kind` set to `gate` and a reference such as
`artifacts/judge/42`. Dry runs and verdicts without a saved record return
an empty `evidence_ids` array and a null checksum.

The journal is `judge/judgements.jsonl` in the adapter state directory.
Each record includes the SHA-256 of the result JSON and rules TOML bytes that
were read. A digest is null when the corresponding input could not be read
within its size limit. Records use the parsed result suite or, when
unavailable, the parsed rules suite. The suite is null when both inputs
could not be parsed.

## Judge rules

The UTF-8 rules file is TOML and can be at most 16 KiB. Its decoded fields
follow [the judge rules schema](schemas/judge-rules.schema.json). Set
`suite` and `max_proof_class` on every rules file.

| Field | Default | Effect |
| --- | --- | --- |
| `suite` | Required | The result must name this suite. |
| `results_file_required` | `false` | A missing per-test results file makes the verdict inconclusive. |
| `results_newer_than_start` | `false` | Requires the per-test file and fails the run if its modification time is earlier than `started`. |
| `max_failed`, `max_errors` | `0` | Fail the run when the corresponding count exceeds the limit, including on a zero exit code. |
| `min_total` | Unset | Fail the run if its total is below this number. Every run needs a positive test total. |
| `no_drop_below_last_pass` | `true` | Compare the total to the last recorded pass for this suite. |
| `allow_drop_percent` | `0` | Allow a decrease of up to this whole percentage of the last passing total, from 0 through 100. |
| `no_survivors` | `false` | Require an explicit survivor count. A positive count fails a run whenever it is reported. |
| `required_manifest_entries` | `[]` | Require files at these root-relative paths with the hashes recorded in the named manifest. |
| `max_proof_class` | Required | Cap the proof class carried by the verdict. |

For required manifest entries, supply `--root NAME` and run from a directory
whose grant covers the entries, such as the bound root. The judge opens the
manifest read-only. Missing entries and hash mismatches fail the run.

After the job ends, a runner can call `oxidepm reap APP --list --json` and
count the distinct PIDs in `jobs[].pids` to fill `survivors`. When the
listing fails, omit the count. The judge uses the count supplied in the
result file.

## What a pass means

The runner executes the tests and records their results. The judge reads those
results and checks that the stated counts, exit status and required file facts
meet the rules. Assess test quality and coverage separately.

The baseline compares each run’s total with its suite’s last recorded pass
to catch dropped tests. Only a recorded pass supplies a new baseline.

Machine proof classes are ordered `bot-proven`, `compiled`, `unit`,
`integration`, `container`. The judge can keep or lower the stated class.
A result claiming `player-seen` or `owner-seen` receives an inconclusive
verdict with `human_proof_class_not_judged` and a null proof class.

## Reference

See the [Artifacts reference](../docs/recipes/artifacts.md) and the
[Run an agent fleet safely](../docs/recipes/agent-fleet.md) walkthrough for a
short command summary and worked example.
