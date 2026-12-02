# unreal

Run Unreal Engine build tools, commandlets and packaged games under OxidePM, with the standard flags of
the engine version, a time limit and a JSON result.

The adapter has two parts:

- the `unreal` **runtime**: the daemon runs what the adapter describes (it builds first when needed, then
  starts the program). The adapter itself reads no file and starts no process for this.
- the `unreal` **command**: the adapter runs one engine program in its sandbox, keeps its log, stops it at
  the time limit and prints the result.

It has been tested against stand-in programs (`tests/fixtures`), not against a real engine install.

## The command

```
oxidepm unreal <ubt|uat|editor-cmd|game> [--engine DIR] [--exe FILE] [--project FILE] [--work DIR]
               [--timeout SECS] [--target NAME] [--platform NAME] [--config NAME]
               [--commandlet NAME] [--engine-version X.Y]
               [--slots N] [--max-load X] [--min-mem-gib X] [--min-swap-gib X]
               [--wait SECS] [--retries N] [-- ARGS...]
```

| Kind | Program | Needs |
| --- | --- | --- |
| `ubt` | `Engine/Build/BatchFiles/Linux/Build.sh` in `--engine` | `--engine`, `--project` |
| `uat` | `Engine/Build/BatchFiles/RunUAT.sh` (`BuildCookRun`) | `--engine`, `--project` |
| `editor-cmd` | `Engine/Binaries/Linux/UnrealEditor-Cmd` | `--engine`, `--project`, `--commandlet` |
| `game` | the packaged game, `--exe` | `--exe` |

`--engine` is an absolute path. `--project`, `--exe` and `--work` (default `.oxidepm/unreal`) must stay
inside the directory the command is run in; a path with `..` or a link that leads out is refused.
`--timeout` is 1 to 3600 seconds (default 3600). Everything after `--` is passed on last.
`--dry-run` shows the command and its gate settings.

The program runs in its own process group, with no input and a small environment of its own
(`PATH=/usr/bin:/bin`, and `HOME` and `TMPDIR` under the work directory); nothing of the adapter's or the
daemon's environment is passed on. At the end (or at the time limit) the whole group is ended, so
nothing the program started stays behind. The exit code of the command is `0` when the program succeeded
(or for a dry run), `1` when it failed, timed out or ran out of wait time, and `2` when the request was refused.

### Result

`--json` prints the result under `result`:

| Field | Meaning |
| --- | --- |
| `ok` | The command completed successfully or was a valid dry run. |
| `exit_code` | The exit code, or `null` when it was stopped at the time limit or ended by a signal. |
| `wall_s` | Seconds the run took. |
| `log` | Path of the final attempt’s log. Empty if the command stopped before starting the program. |
| `key_lines` | Up to 12 lines with errors, results, exit codes or conflict notices. Each has up to 200 characters of text, with control characters replaced by spaces and an ellipsis added when cut. |
| `parsed` | Structured report from the program's output. |
| `engine_version` | `major.minor.patch` from `Engine/Build/Build.version`, or what a packaged game printed; `null` when unknown. |
| `kind`, `timed_out`, `dry_run` | How it was run and how it ended. |
| `argv` | The program and its arguments, as started. |
| `warnings` | For example that the engine version is not in the flag table. |
| `waits` | Reasons the gate waited and seconds spent on each. Recurring resource conditions are totaled within the same load check. |
| `attempts` | Gated program attempts in order, with a 1-based `number`, `log` path and `ended_at` in Unix seconds. |
| `fail_kind` | `conflict`, `build`, `timeout` or `wait` when the command failed. |
| `error` | A message for a conflict or a failed wait. |
| `gate` | In a heavy command’s dry run, the planned lock paths, thresholds and limits. |

### Key lines and the parsed report

The command shows `key_lines` in its text output. The JSON result also includes `parsed`. Fields
that require a matching log line are `null` until one is found. A dry run has an empty report.

| Field | Meaning |
| --- | --- |
| `result_code`, `result_reason` | The last recognized UBT result, AutomationTool exit or commandlet summary sets `succeeded` or `failed`. The default is `unknown`. The reason, when present, is the UBT failure reason or AutomationTool exit name, cut to 200 characters. |
| `exit_code` | The code printed on the AutomationTool exit line. The process exit status still determines the top-level `ok`. |
| `cook_time_s`, `build_time_s` | Seconds reported by the cook command, with commandlet execution time as a fallback. Build time comes from UBT's total execution time or the BuildCookRun time. |
| `errors`, `warnings` | Counts from the last commandlet summary when present. Otherwise the parser counts compiler diagnostics, Unreal error and warning lines, and lines starting with `ERROR:` or `WARNING:`. |
| `first_error` | The first diagnostic error line, with up to two lines each in `before` and `after`. Each line is cut to 200 characters. |
| `conflicting_instance`, `mutex_hash` | Whether the log reported a conflicting instance, and the mutex hash when it contains 8 to 64 hexadecimal characters. |
| `stage`, `stage_complete` | The last started stage (`build`, `cook`, `stage` or `archive`) and whether its matching completion line followed. |
| `shader_stage`, `shaders_compiled` | `none` until shader worker startup or shutdown is reported, `compiling` after workers start, and `done` after the compiler thread exits. The count comes from the last shader total. |
| `markers` | Text following `FIXTURE_MARKER:` on up to 20 lines, cut to 120 characters each. |
| `truncated` | The log contains lines but has no recognized result, or its last stage is still open and no result followed that stage's start. |
| `lines`, `lines_skipped` | Total lines read and the number past the limit of 200,000 lines for the structured report. |

The parser examines up to the first 64 KiB of each line. The adapter continues reading beyond both
limits. Invalid UTF-8 in the report is replaced, and retained text has ANSI escapes and control
characters removed. Log text is never forwarded anywhere. The adapter keeps the local log and
includes bounded excerpts as data in the command result.

## Engine mutex and waiting

UnrealBuildTool names its mutex from the full path to `UnrealBuildTool.dll`, so jobs that use the same
engine view share a mutex. Different engine view paths give UnrealBuildTool separate mutexes.

The `unreal` command takes one heavy slot and then locks the canonical engine directory path for
`ubt`, `uat` and `editor-cmd`. Both locks live in the adapter's state directory under `unreal/locks`
and apply whenever the command runs. You can inspect the lock paths and wait settings with
`--dry-run`. Packaged games start directly.

| Option | Meaning |
| --- | --- |
| `--slots N` | Check the first N shared heavy slots (1 to 4, default 1). Use the same value across callers to enforce a common limit. |
| `--max-load X` | Wait while the machine's one-minute load is higher than X. The default of 0 disables this check. |
| `--min-mem-gib X` | Wait while Linux reports less than X GiB of available memory. The default of 0 disables this check. |
| `--min-swap-gib X` | Wait while Linux reports less than X GiB of free swap. The default of 0 disables this check. |
| `--wait SECS` | Total budget for slot, engine, resource and retry waits (1 to 3300 seconds, default 1800). The daemon also caps the entire invocation at 3600 seconds. |
| `--retries N` | Retry a conflict up to N times (0 to 10, default 5). Delays are 5, 10, 20, 40, then 60 seconds for any remaining retries. |

While blocked, the command prints a reason on stderr when it starts waiting and every 10 seconds
thereafter. A waiting command can print these lines.

```text
unreal: waiting: heavy slot busy
unreal: waiting: engine busy (held by another job, 40 s)
unreal: waiting: machine load 41.2 above 30
```

UnrealBuildTool can still report a conflict with a process started outside the local gate. Each
retry keeps a separate log. When retries are exhausted or the next delay exceeds the remaining wait
budget, the command exits with `fail_kind: "conflict"`. Build failures use `fail_kind: "build"`.

For an app using the `unreal` runtime and the `unreal` tag, a Guard hold for that tag delays the
daemon's build and launch of the held app. The reason appears in `oxidepm status`. For the `unreal`
command, a caller can check a Guard slot pool before starting the verb. The counts are a snapshot.

```sh
oxidepm guard gate --json | jq -e '.result.slots.build.free > 0' >/dev/null &&
  oxidepm unreal ubt --engine /opt/engine-view --project Sample.uproject
```

## Standard flags

The flags are a table (`src/flags.json`), keyed by engine `major.minor`, with one list per kind. Each
known version carries the flags that keep a build from changing the engine and from running wide
(`-NoEngineChanges`, `-MaxParallelActions=8`), a cache and a log inside the project (`-LocalDataCachePath`,
`-abslog`), and `-SkipZenStore` for cook and commandlets on the versions that take it. An engine version
that is not in the table gets a conservative set (project and log only) and a warning. Adding a version
is a data change with a test.

## The runtime

An app with the runtime `unreal`:

- `command` is the `.uproject` for `ubt`, `uat` and `editor-cmd`: the daemon runs the engine program of
  that name, which has to be on the app's search path (`Build.sh`, `RunUAT.sh`, `UnrealEditor-Cmd`).
- for `game`, `command` is the packaged game's executable inside the app directory. The daemon only
  starts a game that a build step made, so `options.build` (`ubt` or `uat`) and `options.project` are
  required; that build runs first.

Options (`adapters.unreal` in the app's configuration): `kind`, `engine_version` (`5.5`; the runtime
reads no file, so it cannot find it itself), `target`, `platform` (`Linux`), `config` (`Development`),
`commandlet`, `build`, `project`, `work`.

## What the manifest allows

The adapter asks for these permissions, and `oxidepm adapter` shows them before it is enabled:

- **spawn: any program.** The command starts engine programs, which are shell scripts that start many
  more tools; a list of names cannot describe them.
- **read: any file.** The engine and its libraries are read; the engine directory is not known in advance.
- **write: the directory the command is run in, and the adapter's own state directory.** Nothing else.
  Programs the adapter starts inherit this limit, so an engine program cannot write to the engine
  directory, the home directory or anywhere outside the project. The standard flags keep builds from
  needing that (`-NoEngineChanges`, project-local cache and log); an engine step that still insists on
  writing elsewhere fails, and the log says where.
- **network: none.** **Environment: nothing passed on.** **Daemon access: read only.**
- **memory: 512 MiB** for the adapter and what it starts.

The runtime part needs none of this: the daemon runs the steps itself.

## Not covered yet

- A run against a real engine install: the flag table is checked against the stand-ins, not against
  UnrealBuildTool, the automation tool or a cook.
- Engine programs that need to write outside the project directory (see the write limit above).
- The process group is the adapter's own; the daemon's reaper is not used by the command yet.
