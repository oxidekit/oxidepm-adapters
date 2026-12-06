# Runs

Runs starts a program under caps and keeps an append-only record of every run.
It runs as an OxidePM tool adapter and uses its own state directory. This
first section covers the run record, the caps and the campaign lock that later
commands build on.

## Commands

| Command | Result |
| --- | --- |
| `oxidepm runs noop CAMPAIGN [--source ID] [--tree HASH]` | Write one run that does nothing and passes. |
| `oxidepm runs list [--campaign NAME] [--limit N]` | List runs, latest first, one line per run. |
| `oxidepm runs show RUN_ID` | Show every record of one run. |
| `oxidepm runs verify` | Check the record chain and report the first broken line. |
| `oxidepm runs-exec CAMPAIGN [--wall SECS] [--money-cap N --unit-cost N --unit-secs N] [--source ID] [--tree HASH] -- PROGRAM [ARGS...]` | Run a program in the current directory under the caps. |
| `oxidepm runs-campaign start SPEC [--budget SECS] [--only AREA[,AREA]]` | Save the spec and begin a campaign. |
| `oxidepm runs-campaign step NAME [--budget SECS]` | Run pending campaign rows. |
| `oxidepm runs-campaign resume NAME [--budget SECS] [--only AREA[,AREA]]` | Verify the original spec and continue an unfinished campaign. |
| `oxidepm runs-campaign stop NAME` | Request a stop for an unfinished campaign. |
| `oxidepm runs-campaign status NAME` | Show the current verdict, rows and totals. |
| `oxidepm runs-campaign report NAME` | Show the verdict, rows and summary checksum. |
| `oxidepm runs-soak watch NAME --app APP [OPTIONS] [-- PROBE ARGV...]` | Sample an app over one slice and check for alarms. |
| `oxidepm runs-soak series NAME [--last N]` | Read recent samples. |
| `oxidepm runs-soak show NAME [--after SEQ]` | Read recorded alarms. |
| `oxidepm runs-flaky scan NAME [OPTIONS] -- PROGRAM [ARGS...]` | Detect intermittent and consistent test failures. |
| `oxidepm runs-flaky known add NAME TEST --reason TEXT --expires YYYY-MM-DD` | Excuse an identified failure through its expiry date. |
| `oxidepm runs-flaky known list NAME` | List known failures and expiry dates. |
| `oxidepm runs-flaky known remove NAME TEST` | Remove a known failure. |
| `oxidepm runs-flaky history NAME [--last N]` | List recent test scans. |
| `oxidepm runs-timing pair SPEC [--rounds N]` | Compare baseline and candidate timing. |
| `oxidepm runs-timing show NAME` | Read the last comparison. |
| `oxidepm runs-fresh clone SPEC [--commit SHA] [--keep]` | Clone a local repository and check a detached commit. |
| `oxidepm runs-release preflight SPEC` | Check local release evidence and save a private report. |
| `oxidepm runs-proof run SPEC` | Run commands and check their log markers. |
| `oxidepm runs-proof show RUN_ID` | Read the saved verdict and proof level. |
| `oxidepm runs-proof ack RUN_ID [--note TEXT] [--approval ID]` | Request or record a human acknowledgement. |

The global `--dry-run` flag shows what `noop`, `runs-exec`, `runs-campaign`,
`runs-soak watch`, a write command in `runs-flaky`, `runs-timing pair`,
`runs-proof run`, `runs-fresh clone` or `runs-release preflight` would do.
The preview starts no program, takes no lock and writes no record.
Use `--json` for the full result.

A campaign name is lower-case letters, digits, `-` and `_`, up to 64
characters. `--source` and `--tree` are labels the caller chooses (a commit id
and a tree hash, for example); runs stores them and does not check them.

## Runs, records and states

A run moves through preflight, running, judging and, when it did not pass,
rolling back. Each step is one JSON line in `runs/records.jsonl` in the adapter
state directory. A line holds the run id, verb, campaign, a hash of the scope
(verb, campaign, directory and command), the source and tree labels, the caps,
the state and a detail object. Each line also holds the hash of the line before
it, so `verify` finds an edited or removed line. `list` folds the lines to the
last one of each run.

Final states are `passed`, `failed`, `capped` (a cap ended the run),
`aborted` (the adapter was stopping), `rolled_back` and `refused` (preflight
said no, or the campaign was busy). A write cut short by a crash is skipped
when reading and closed off by the next append. The file and its directory are
private to the user and the adapter refuses a file others can read.

## Caps

- Wall time: `--wall` seconds, 1 to 3500, 300 when not given. When it passes,
  the program's process group is sent SIGTERM, then SIGKILL after two seconds.
- Money: a number the caller declares. The first unit is counted when the run
  starts and one more for each `--unit-secs` the run stays alive, each costing
  `--unit-cost`. The run is stopped before the count would pass `--money-cap`.
  Runs only counts and stops; it never spends or contacts a payment service.
  All three numbers go together.
- One run at a time for each campaign name. A second run of an active campaign
  is refused and the refusal is recorded. The lock goes away when the adapter
  stops.

The program starts as the leader of a new session and process group, and the
whole group is ended by group id, never by name, when a cap is reached, when
the adapter stops and when the program ends (any survivors are sent SIGKILL).
A program that moves a child into another session leaves the group and is not
ended by this method. Until the daemon tracks adapter jobs itself, the group is
the only handle.

The program's output goes to `runs/logs/RUN_ID.log` in the state directory; the
reply names the file and its size and does not echo it.

## Why exit 0 is not a pass

Exit status says how the program ended. A pass line says the expected work
was reported in the log. Use `--pass-line REGEX` to require a matching line
and repeat `--forbid REGEX` to reject unexpected output. For example:

```sh
oxidepm runs-exec build --pass-line '^BUILD OK$' --forbid '^ERROR:' -- ./build.sh
```

A capped, aborted, signaled or nonzero run fails first. A forbidden line wins
over a pass line, even if it appears later in the log. A run with only
`--forbid` still needs a pass line to pass. Without either flag, the weak form
uses only the exit status and writes no summary.

Patterns are limited to 256 characters and use the linear-time regex engine.
The judge scans up to 64 MiB of log and matches against the first 64 KiB of
each line. It replaces invalid UTF-8 while matching. Use anchors to match a
whole line within those limits.

## Summary format

A line-judged run writes a private JSON file at `runs/summaries/RUN_ID.json`
relative to the adapter state directory. The
[summary schema](schemas/runs-summary.schema.json) defines
`schema: "runs-summary"` and `version: 1`. The file carries the run and
campaign IDs, the caller's source and tree labels, the overall verdict,
coverage areas, row results and the finish time in Unix milliseconds.
Each row includes its verdict, a failure code or null, a short message, the
relative log path, a SHA-256 of the entire log and the time the row ended.
Runs with any failed row or zero rows have verdict `FAIL`. A passing set of
rows that covers only some declared areas has verdict `PARTIAL PASS`.

The final record stores the relative path in `detail.summary` and the
summary file's SHA-256 in `detail.summary_sha256`. The plain reply prints a
JSON evidence link with `kind` set to `gate`, `ref` set to the summary path
and `checksum` set to that SHA-256.

## Export for artifacts

`runs-exec` judges a row from its log. `artifacts judge` judges a run from
structured results and records its evidence. Add `--result-json PATH` to a
line-judged invocation to write a schema 1 result under the working directory.
The result points to a copy of the summary next to it, relative to the working
directory. Pass the result path to `artifacts judge` from that directory.
The export uses the `bot-proven` proof class by default and accepts a class
with `--proof-class`. Use a new output path each time.

## Campaigns

A campaign runs an ordered list of rows. Start it from the project directory.
When the reply says `paused`, use `step` from the same directory. A person or
an OxidePM cron app can make that call. The budget defaults to 3000 seconds
and accepts 1 to 3300 seconds. Runs starts a row only if its timeout fits in
the time left. Each relayed call has a 3600-second limit, so a campaign can
span several calls and the tool can exit between them.

```sh
oxidepm --dry-run runs-campaign start soak.toml
oxidepm runs-campaign start soak.toml --budget 1200
oxidepm runs-campaign status nightly
oxidepm runs-campaign step nightly --budget 1200
oxidepm runs-campaign report nightly --json
```

Save the spec as TOML under the project directory. This example assumes
`tools/smoke.sh` and `tools/soak.sh` are executable and `corpus/` and
`checks/` exist under that directory.

```toml
name = "nightly"
total_wall_secs = 10800
protect = ["corpus/"]
areas = ["smoke", "soak"]

[money]
cap = 180
unit_cost = 1
unit_secs = 60

[[rows]]
id = "smoke"
area = "smoke"
argv = ["./tools/smoke.sh", "--quick"]
dir = "checks/"
timeout_secs = 120
pass_line = "^SMOKE OK$"
forbid = ["^ERROR:"]

[rows.env]
CHECK_MODE = "smoke"

[[rows]]
id = "soak"
area = "soak"
argv = ["./tools/soak.sh", "--duration", "900"]
timeout_secs = 1000
pass_line = "^SOAK OK$"
```

Specs can contain up to 200 rows and 64 KiB. A row ID starts with a lowercase
letter or digit and uses up to 32 lowercase letters, digits, underscores or
hyphens. IDs are unique within a campaign. Every row needs a `pass_line`.
Each `argv` has 1 to 64 strings of at most 4096 bytes and each row timeout
is 1 to 3300 seconds. The optional `dir` sets the row's working directory.
Runs validates the spec, working directories and declared `protect` paths
against the project directory. If `areas` is present, a row's area must
appear in it.

The optional `total_wall_secs` caps cumulative row time at up to seven days.
Each completed row's time is rounded up to whole seconds. Runs starts a row
only when its full timeout fits in the remaining wall time. The optional
`money` table applies across every call. Runs counts the declared unit cost at
row start and each additional `unit_secs`. A row starts only when the remaining
budget covers its first unit. The money cap is an accounting number supplied by
the caller. Runs only counts those units. The report and run record give the cap
reason and identify a row that could not start.

Protected paths are checked before and after each row. Runs walks them read-only,
skips symlinks and records entries it could not read. It compares size and
modification time for existing files. Removing or changing a file fails the
row with `protected_path_changed`. A row may add new files.

Runs looks up bare program names in `/usr/local/bin`, `/usr/bin`, then
`/bin`. The target must be an executable regular file under `/usr`, `/bin`
or `/lib`, with group and other write bits cleared. Runs keeps the lookup
name when invoking a symlink, so a multicall binary can select its command.
A program path containing a slash is resolved against the project
directory. It must resolve to an executable regular file inside that
directory. That rule applies even when a row specifies `dir`. Program paths
reject `..` components. Programs and their children inherit the adapter's
sandbox. At the end of a row, Runs ends processes still in the row's group.

Descendants that start a new session are not ended by the campaign. Runs
reports the original process group ID. Use `oxidepm reap` to check for and
clean up surviving processes.

Each row starts with a cleared environment. Runs supplies the fixed system
`PATH`, the default locale `C.UTF-8`, and a private `HOME` and `TMPDIR`
under the campaign state directory. The optional `env` table adds up to 16
variables. A name starts with an uppercase ASCII letter and uses up to 32
uppercase letters, digits or underscores. Values can have up to 512 bytes.
Runs reserves `PATH`, `HOME`, `TMPDIR` and names starting with `LD_`,
`DYLD_` or `OXIDEPM_`.

A dry run validates the spec and resolves the selected programs. A regular
start saves a private copy of the spec alongside the row state under
`runs/campaigns/NAME/` in adapter state. Campaign names identify saved runs.

`step` uses the saved copy. `resume` also checks the original spec file. Resume
exits 3 if its SHA-256 changed or the working directory or command scope
differs. Supply a new campaign name for a different scope. A passed, failed,
capped or stopped campaign is finished.

If the adapter dies during a row, the next `step` or `resume` records the run
as aborted and marks the row interrupted. Check `oxidepm reap --all --list`
for surviving processes. Resume exits 3 until you pass
`--rerun-interrupted`. Each row must be safe to run again. Run totals reflect
the time and cost measured by completed supervision.

`stop` is safe to repeat. A live step sees the stop request and ends its
current process group. It records the row as aborted and the campaign as
stopped. An idle campaign is marked stopped immediately. A row's run record
shows that its group was swept and which signals were sent.

Start or resume with `--only core,docs` to select declared areas. The campaign
marks excluded rows skipped. A successful campaign with missing area coverage
is labelled `PARTIAL PASS` in text and JSON. A failure stops the campaign and
skips later rows.

`report` and `status` show the current verdict, each row's status, seconds and
code, and overall seconds and units. Finished campaigns include a summary path
and its SHA-256. Unfinished campaigns show `paused`. Use the global `--json`
flag to get the structured result.

This OxidePM app steps a campaign from its project directory at the top of
every hour. Stepping has fixture coverage. The cron example has not been run
against a long soak.

```toml
[[apps]]
name = "nightly-step"
binary = "/usr/local/bin/oxidepm"
args = ["runs-campaign", "step", "nightly"]
cwd = "/work/checks"
restart = "never"
restart_cron = "0 * * * *"
```

## Soak monitor

Use a soak name for one app and one sampling configuration. Each
`runs-soak watch` call adds a slice to that name's series. A slice defaults
to 3000 seconds and can run for up to 3300 seconds. The interval defaults to
30 seconds. Run the same command from a campaign row or a cron app to
continue the series. Give the campaign row enough time for the slice and
probe cleanup. Use global `--dry-run` to see the plan.

```sh
oxidepm runs-soak watch nightly --app worker --disk-dir results \
  --max-rss-mib 512 -- ./local-check
oxidepm runs-soak series nightly --last 20
oxidepm runs-soak show nightly --after 5
```

RSS is the daemon's resident-memory estimate for the app's whole process
tree. A missing app process ends the slice with `process.gone`. Descriptor
counts are unavailable to sandboxed adapters, so `fds` is null in samples.

Disk size is the sum of regular file sizes under a directory in the working
directory or adapter state. The walk skips symlinks and visits up to 200,000
entries. There is at most one disk reading per minute. An incomplete reading
is absent. Probe latency is the runtime in milliseconds of a successful
local command. A failed or timed-out probe produces no latency reading.
The probe defaults to a five-second timeout and uses the same clean
environment, program lookup and process-group cleanup as a campaign row.
Runs has no network access. Use Sentinel for network checks.

A trend can detect sustained growth while the current reading is still
below a fixed ceiling. The monitor fits a line to at least 20 measurements
in the last 60 minutes by default. A trend alarm requires a positive slope,
a slope t statistic of at least 4, and growth at or above the configured
rate. Use `--window` to change the window in minutes.

| Measurement | Trend alarm | Default rate per hour | Optional ceiling |
| --- | --- | --- | --- |
| App tree RSS | `trend.rss` | 10 MiB | `--max-rss-mib` |
| Disk size | `trend.disk` | 50 MiB | `--max-disk-mib` |
| Local probe latency | `trend.probe` | 50 ms | |

For example, `soak nightly trend.rss slope 60 per hour` means the estimated
RSS increased by 60 MiB per hour over the fitted window. This exceeds the
default 10 MiB per hour threshold. Compare the last RSS sample with the app's
ceiling to decide how quickly it needs attention. A ceiling can also fire
independently as `max.rss` or `max.disk`.

A trend or ceiling alarm of the same code repeats at most once per hour.
Each watch returns the fits, last sample, alarms and end reason in
`--json`. A slice ends when its time elapses, the app is gone, or it has
recorded five alarms. Runs submits one short audit note per alarm. Daemons
that redact note text log an adapter-tagged entry. The full alarm is
available in `runs-soak show`.

The private sample log keeps up to 2 MiB and 20,000 points. Older data is
compacted into five-minute means after six hours. When the data still fills
the log, the oldest entries are dropped. The alarm log keeps the last
1,000 alarms. Both logs preserve increasing sequence numbers across slices.
`series` returns up to 300 points per call.

## Flaky tests

`runs-flaky scan` runs one test command repeatedly from the working directory.
It defaults to 20 runs, a 600-second timeout per run and a 3000-second total
budget. Use `--runs`, `--timeout` and `--budget` to change those limits. If
the budget runs out, the result reports how many runs finished or were
attempted and marks an unfinished scan `incomplete`. Use global `--dry-run`
to see the command and limits before running it.

```sh
oxidepm runs-flaky scan timing --runs 20 -- ./run-timing-test
oxidepm runs-flaky history timing --last 5
```

The test command uses the same program lookup and clean environment as a
campaign row. Give it one result per line.

| Format | Accepted lines |
| --- | --- |
| `cargo` (default) | `test name ... ok`, `test name ... FAILED` or `test name ... ignored` |
| `tap` | `ok 1 - name` or `not ok 1 - name` |
| `regex` | A linear `--line-regex` with named groups `name` and `status`. Statuses `ok`, `pass` and `passed` count as passing, regardless of case. |

A run with zero parsed test results is `unparsed` and fails the scan. Pass
rates use reported passes and failures. Ignored results are counted
separately. A test passes if all of its reported executions pass, is
`flaky` if it has both passes and failures, and is `consistent` if all
of its reported executions fail. A test that failed every run is a
`new-regression` if it passed every run of the previous complete scan.
The result includes up to 20 failed run numbers per test. A scan fails on
an unexcused test failure, a command error or an incomplete result.

Use `runs-flaky known add NAME TEST --reason TEXT --expires YYYY-MM-DD` to
excuse a named failure through a UTC date at most 90 days ahead. An active
entry changes the verdict to `excused`. Expired entries are shown in
the scan and cease to excuse failures. Inspect or delete entries with
`runs-flaky known list NAME` and `runs-flaky known remove NAME TEST`.

The command displays a preview of the test results. The complete latest
result is `flaky/NAME/latest-scan.json` in the private adapter state
directory. History retains 200 scans with pass counts for up to 2,000
tests per scan. Each scan aggregates up to 20,000 test names. Output
beyond the parser's bounds makes the scan incomplete.

The intended first use is the intermittent timing test in the OxidePM
repository. The project maintainer runs that test through the detector.

Library callers can supply their own `flaky::Runner`. Build a `Config`
with a run count, per-run timeout and total budget, then pass it and the
runner to `flaky::scan`. The returned result includes the full per-test
counts and verdicts.

## Reading a timing verdict

Run both commands from the same project with `oxidepm runs-timing pair
compare.toml`. Runs alternates baseline and candidate and runs each command
three times by default. The optional `--rounds N` overrides the spec's round
count, from 1 to 20. `oxidepm --dry-run runs-timing pair compare.toml` checks
the spec and shows the plan. `oxidepm runs-timing show NAME --json` reads the
last completed comparison. The result and its per-run logs are in
`timing/NAME/` under the private adapter state directory.

```toml
name = "build"
rounds = 3
timeout_secs = 120
noise_pct = 5
settle_secs = 1

[baseline]
argv = ["./baseline.sh"]
ok_line = "^BUILD OK$"

[candidate]
argv = ["./candidate.sh"]
ok_line = "^BUILD OK$"
```

Each arm follows the campaign rules for program lookup, working directory
and environment. An `ok_line` is optional. When set, the bounded log judge
requires a matching line on a successful exit. Each command has a timeout
from 1 to 1500 seconds. `settle_secs` optionally pauses from 0 to 60 seconds
between runs. The invocation has a 3500-second work budget.

The comparison uses the median of each arm. The threshold is the largest of
`noise_pct` (5% by default) and the two relative spreads. An arm's spread
is its longest duration minus its shortest duration, divided by its median.

| Verdict | Meaning | Exit code |
| --- | --- | --- |
| `noise` | The median difference is within the threshold or the timing ranges overlap. | 0 |
| `real-faster` | The candidate exceeds the threshold for improvement and every candidate run is faster than every baseline run. | 0 |
| `real-slower` | The candidate exceeds the threshold for regression and every candidate run is slower than every baseline run. | 1 |
| `inconclusive` | The comparison could not finish, a run failed or timed out, or host measurements could not support a verdict under the configured limits. | 3 |

For example, baseline times of 100, 101 and 102 ms have a median of 101 ms.
Candidate times of 128, 130 and 132 ms have a median of 130 ms. Both spreads
are below 5%, and the ranges are separate. The candidate is 28.7% slower,
so the verdict is `real-slower`. For `noise`, check the ranges before
repeating with more rounds. For `inconclusive`, check the reported reason
and any failing run's log before repeating.

Host load is unavailable inside the sandbox. The result reports
`host_metrics: "unavailable"` with null load, memory, swap and CPU pressure
fields. The timing comparison still uses the interleaved runs and spreads,
and the verdict says `host load not measured`. Set `require_host_metrics =
true` when the evidence must include host measurements. A missing required
measurement then makes the comparison `inconclusive`.

With a source that supplies host metrics, load above `max_load` at either
end of a run makes the verdict `inconclusive`. Heavy background work can
distort durations. The result identifies the run and peak load so you can
repeat the comparison when the host is quieter. `max_load` defaults to half
the available CPU count. CPU pressure data is optional.

## Fresh-clone gate

`oxidepm --dry-run runs-fresh clone SPEC` previews a local clone and its
steps. `oxidepm runs-fresh clone SPEC` runs the gate and writes a
checksummed summary with the source commit and tree.

```toml
name = "smoke"
source = "../local-repository"
scan_list = "release-patterns.txt"

[[steps]]
id = "build"
argv = ["sh", "-c", "make smoke && echo 'SMOKE OK'"]
timeout_secs = 120
pass_line = "^SMOKE OK$"
forbid = ["^ERROR"]
```

The spec and optional scan list must be in the invocation directory. Supply
a local working tree as `source`. To check a remote revision, clone or update
it outside Runs first. The adapter has no network access. By default the gate
checks the source's HEAD. A `commit` in the spec or a `--commit SHA` argument
selects another commit already present in the source.

The gate checks out the exact commit in a private directory with hooks and
templates disabled, and removes the clone's origin before running the steps.
Steps run in order with a clean environment and a timeout. Each step must
print its `pass_line` and can declare `forbid` patterns, a relative `dir` in
the clone and `env` values. The first failing step stops execution. A pass
requires that HEAD and its tree still match the selected source and that
Git reports a clean worktree, including untracked files.

The optional scan list accepts up to 200 regular expressions, one per line.
Blank lines and lines beginning with `#` are skipped. The scan checks tracked
regular text files up to 1 MiB and reports up to 100 `file:line:pattern-index`
findings. A match fails the gate. The scan reports locations and leaves the
files intact.

Runs removes its private work directory after the gate finishes. Use
`--keep` to retain it and print its path. Later live invocations clean up
abandoned run directories older than one hour.

## Release preflight

Preview a local checklist with `oxidepm --dry-run runs-release preflight release.toml`.
Run the checklist with `oxidepm runs-release preflight release.toml`. Copy
[the sample spec](examples/release-sample.toml) and set the repository, evidence files
and scan pattern list for your checkout. The preview validates the spec and pattern
list without running Git or creating a report.

Use a repository inside the current directory, or set `repo = "."` when the current
directory is the repository. The version and changelog paths are relative to the
repository. The version pattern must identify exactly one capture on one line at
HEAD. If a changelog check is configured, its file must have a line matching
`must_contain` after replacing `{version}`. Place local inputs and artifact output
outside the repository or in ignored paths so they leave the worktree clean.

Supply version 1 Runs summaries for the full commit and tree object IDs being
checked. For line-judged test runs, give `runs-exec` both `--source` and `--tree` when
recording the evidence. Supply the fresh-clone result from `runs-fresh` for the
same source commit and tree. Summary paths can point inside the current directory
or use the adapter's `runs/summaries/…` paths. Every listed test summary needs
consistent evidence and full coverage for a PASS. Check that your list covers the
test runs you intend to require.

The caller supplies a UTF-8 pattern list with one regular expression per line.
Blank lines and lines beginning with `#` are ignored. The scan checks tracked
regular text at HEAD. With `since_tag`, it also checks lines added between that
tag and HEAD, using the tag's resolved commit. Locations use one-based line and
pattern numbers. The report counts binary files, files over 2 MiB and symbolic
links that were skipped, and identifies display truncation after 200 hits.
Paths with control or non-ASCII bytes use percent escapes. Very long location
strings are shortened, and paths that themselves match a pattern are redacted.
Submodules and scans that exceed the path, byte or time budget make coverage
incomplete. The tree and diff each have a 64 MiB read budget. The diff budget
includes both blobs of a modified file and the patch. A modified path is counted
as skipped when either side exceeds the per-file limit or is binary. Check the
coverage counts before relying on the report.

When `[artifacts]` is configured, the report lists regular file sizes and a
`sha256sum -c` checksum list with paths relative to the artifact directory.
Symbolic links are counted and skipped. The per-file limit defaults to 500 MiB.
Files over the limit are listed with their sizes. An unreadable artifact or an
exhausted walk or hashing budget makes the artifact check fail.

Add `[[known_red]]` records with a check `id`, a short `reason` and an `expires`
date in `YYYY-MM-DD` form. You can also supply these records in a separate TOML
`known_red_file`. The expiry includes that UTC date. An active entry can
document a branch, version or changelog mismatch, a recorded test failure with
current evidence, or an oversized artifact. Dirty worktrees, evidence errors,
fresh-clone failures, marker hits and incomplete scans still block readiness.

A `READY` checklist exits 0. `NOT READY` exits 1. The JSON report lives in
`runs/reports/RUN_ID.json` under the adapter's private state. The matching
version 1 summary lives in `runs/summaries/RUN_ID.json`, and the reply supplies
paths and SHA-256 hashes for both. Optional checks show `SKIP`. A documented
known failure shows `KNOWN-RED` with its reason and expiry in the report.

### What preflight does not do

Preflight is advisory and uses the Runs grant with network access disabled.
It reads the supplied evidence and leaves building, test execution, tagging,
pushing, signing and uploading to the caller.

## Proof runs

Preview and run a proof spec with `oxidepm --dry-run runs-proof run SPEC` and
`oxidepm runs-proof run SPEC`. The spec file and all row working directories must be
inside the invocation directory. Each row runs an argument array with a clean
environment, its declared timeout, and a private combined stdout and stderr log.

This complete spec runs an input smoke command with keyboard and controller profiles.
Rows run once for each listed profile. A profile's environment overrides the
row's declared values, and its extra arguments follow the row's arguments.

```toml
name = "input-smoke"
source = "sample-build"
tree = "sample-tree"

[[rows]]
id = "input"
argv = ["sh", "-c", 'printf "%s\n" READY "glyph=$1" FRAME FRAME', "fixture"]
timeout_secs = 10
profile = ["keyboard", "controller"]

[[profile]]
name = "keyboard"
env = { DEVICE = "keyboard" }
extra_argv = ["keys"]

[[profile]]
name = "controller"
env = { DEVICE = "controller" }
extra_argv = ["pad"]

[[expect]]
id = "ready"
kind = "must"
text = "READY"

[[expect]]
id = "no_fatal"
kind = "must_not"
pattern = "^FATAL"

[[expect]]
id = "frames"
kind = "count"
text = "FRAME"
count = 2

[[expect]]
id = "keys_glyph"
kind = "must"
text = "glyph=keys"
profile = "keyboard"

[[expect]]
id = "pad_glyph"
kind = "order"
pattern = "^glyph=pad$"
after = "ready"
rows = ["input"]
profile = "controller"
```

`name` identifies the proof. `source` and `tree` are optional labels.
Each row needs an `id`, `argv` and a `timeout_secs` from 1 to 3300. A row can
also specify `dir`, `env` and a list of `profile` names. Each expectation
has a unique `id` and either literal `text` or a regular expression in
`pattern`. Add `rows` to restrict it to listed IDs or `profile` to restrict
it to one profile. Each row invocation needs at least one applicable `must`.

- `must` requires a matching line.
- `must_not` fails on any matching line.
- `count` counts matching lines. Use an exact `count` or inclusive `min`
  and `max` bounds. Either bound may be omitted.
- `order` compares the first match with the first match of the earlier
  expectation named by `after`. They must match on distinct lines in order.

Failures name the expectation ID and its one-based position in the spec.
A nonzero exit, a signal, a timeout or an incomplete log also fails the row.
A spec can run up to 200 rows and 800 expectation checks including profiles.
Proof checks use a 64 KiB line limit and a 64 MiB scan limit for each row log.

A proof run records `bot-proven` with its PASS or FAIL verdict. A person can
record that they saw the proof using the approval inbox.

```sh
oxidepm runs-proof ack RUN_ID --note "Checked input on both controllers"
oxidepm approvals approve APPROVAL_ID
oxidepm runs-proof ack RUN_ID --approval APPROVAL_ID
oxidepm runs-proof show RUN_ID
```

The `runs.proof.ack` approval binds the run ID, summary checksum and note.
The final acknowledgement consumes the approval and records its human
decider. `show` reports `player-seen` while the acknowledgement matches
the saved summary and the daemon confirms the consumed approval.

## Recipes

Step-by-step pages with runnable examples and the proof level of each step:

- [Run a soak with caps and resume](../docs/recipes/run-a-soak-with-caps-and-resume.md)
- [Find flaky tests](../docs/recipes/find-flaky-tests.md)
- [Gate a release](../docs/recipes/gate-a-release.md)
- [Publish docs](../docs/recipes/publish-docs.md)

## Grant

`oxidepm adapter enable runs` asks for the following, and nothing else:

| Grant | Value | Used for |
| --- | --- | --- |
| host | read, opted-in scope | app tree RSS from the daemon status snapshot |
| network | none | the sandbox must enforce this |
| fs read | any | the program and its tools need the system files |
| fs write | the adapter state directory and the directory the command was started in | the record, the logs and the program's own work |
| spawn | any program | commands run by `runs-exec`, campaigns, local soak probes and timing pairs |
| environment | none passed | the adapter starts with the daemon's plain environment |

`runs-exec` and `runs-campaign` are dangerous verbs because their programs can
write within the allowed directories. Programs inherit the adapter's network
and write limits. The adapter starts only if the sandbox can enforce both.

## Proof in containers

With OxidePM core checked out next to this repository, run from the adapters
checkout on a Linux x86_64 machine with Docker. Use private directories on
your build disk.

```sh
runs/tests/container/run.sh /mnt/build-2/oxidepm/home/runs-proof /mnt/build-2/oxidepm/target/runs-proof
```

Each run prints its results directory and one `PASS`, `FAIL` or `SKIP` line
per scenario. An aarch64 run uses a cross-compiled build and needs Docker
Buildx and registered QEMU emulation. The containers use a private daemon
home, have no Docker socket or external network, and use fixture programs.
The script imports seven adapters from its test bundle. The smoke matrix
is a library. Cargo compiles its test harnesses and the same container
runs them with the fake backend.

The `docs-examples` scenario extracts every marked example from the pages in
[docs/recipes](../docs/recipes) and runs it against the fixtures. A fenced `sh` or
`toml` block starts with `# example: NAME` (run in order, in one directory per
name) or `# not run: REASON`. A `toml` block adds `# file: PATH`. An `sh` block
can add `# expect: exit N, verdict WORD` or `, text STRING`, and the page's
sample output after it must contain that word. A block without a marker fails
the scenario.

The results directory contains `proof-levels.json`, a Markdown copy of
the proof table, and a version 1 Runs summary for each container that
reported results. Sandbox capability details are included. `SKIP` with
a no-enforcement reason means the sandbox denial check could not run.
A failing scenario ends that container's suite. A group with no passing
scenario is listed as `not proven` by the container run.

The x86_64 run below used Landlock and seccomp. The cross-compiled aarch64
run stopped at adapter enablement when the sandbox launcher could not
start under QEMU. The remote docs-publish and device verbs have fixture
integration tests in the workspace.

| Group | x86_64 | aarch64 | Still open |
| --- | --- | --- | --- |
| Adapter import and enable | container-tested | not proven | — |
| Runs records, execution and judge | container-tested | not proven | — |
| Campaign | container-tested | not proven | — |
| Soak | container-tested | not proven | — |
| Flaky tests | container-tested | not proven | — |
| Timing | container-tested | not proven | — |
| Runs proof | container-tested | not proven | — |
| Fresh clone | container-tested | not proven | — |
| Release preflight | container-tested | not proven | — |
| Remote deploy | container-tested | not proven | owner-seen (real deploy host) |
| Remote docs publish | not proven | not proven | owner-seen (real docs-publish host) |
| Remote device | not proven | not proven | owner-seen (real Batocera device) |
| Rolling upgrade | container-tested | not proven | owner-seen (real service) |
| Deploy and diff aliases | container-tested | not proven | — |
| Unreal command and runtime | container-tested | not proven | owner-seen (real Unreal engine) |
| Unreal package | container-tested | not proven | owner-seen (real Unreal engine and package) |
| Unreal fixture | container-tested | not proven | owner-seen (real Unreal engine) |
| Smoke matrix library | container-tested | not proven | owner-seen (real container engine backend) |
| Sandbox denials | container-tested | not proven | — |
| Recipe examples | container-tested | not proven | — |
