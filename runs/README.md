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

The global `--dry-run` flag shows what `noop`, `runs-exec`, or `runs-campaign`
would do. It starts nothing, takes no lock and writes no record. Use `--json`
for the full result.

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

## Grant

`oxidepm adapter enable runs` asks for the following, and nothing else:

| Grant | Value | Used for |
| --- | --- | --- |
| host | read, opted-in apps only (the narrowest the format allows) | not used |
| network | none | the sandbox must enforce this |
| fs read | any | the program and its tools need the system files |
| fs write | the adapter state directory and the directory the command was started in | the record, the logs and the program's own work |
| spawn | any program | programs run by `runs-exec` and campaigns |
| environment | none passed | the adapter starts with the daemon's plain environment |

`runs-exec` and `runs-campaign` are dangerous verbs because their programs can
write within the allowed directories. Programs inherit the adapter's network
and write limits. The adapter starts only if the sandbox can enforce both.
