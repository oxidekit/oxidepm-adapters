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

The global `--dry-run` flag shows what `noop` or `runs-exec` would do. It
starts nothing, takes no lock and writes no record. Use `--json` for the full
records.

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

## Grant

`oxidepm adapter enable runs` asks for the following, and nothing else:

| Grant | Value | Used for |
| --- | --- | --- |
| host | read, opted-in apps only (the narrowest the format allows) | not used |
| network | none | the sandbox must enforce this |
| fs read | any | the program and its tools need the system files |
| fs write | the adapter state directory and the directory the command was started in | the record, the logs and the program's own work |
| spawn | any program | the program given to `runs-exec` |
| environment | none passed | the adapter and the program get the daemon's plain environment |

`runs-exec` is a dangerous verb because it runs any program, and anything the
program can reach in those directories is open to it. Network is off for the
program as well, because it inherits the sandbox. The sandbox must enforce the
network and write limits or the adapter does not start.
