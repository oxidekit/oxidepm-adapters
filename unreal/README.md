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
               [--commandlet NAME] [--engine-version X.Y] [-- ARGS...]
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
`--dry-run` prints the command that would run and starts nothing.

The program runs in its own process group, with no input and a small environment of its own
(`PATH=/usr/bin:/bin`, and `HOME` and `TMPDIR` under the work directory); nothing of the adapter's or the
daemon's environment is passed on. At the end (or at the time limit) the whole group is ended, so
nothing the program started stays behind. The exit code of the command is `0` when the program succeeded
(or for a dry run), `1` when it failed or timed out, and `2` when the request was refused.

### Result

`--json` prints the result under `result`:

| Field | Meaning |
| --- | --- |
| `ok` | The program exited with code 0 and was not stopped. |
| `exit_code` | The exit code, or `null` when it was stopped at the time limit or ended by a signal. |
| `wall_s` | Seconds the run took. |
| `log` | Path of the log: everything the program printed. |
| `key_lines` | Up to 12 lines worth reading (errors, results, exit codes, a conflicting instance), each cut to 200 characters with control characters removed. |
| `engine_version` | `major.minor.patch` from `Engine/Build/Build.version`, or what a packaged game printed; `null` when unknown. |
| `kind`, `timed_out`, `dry_run` | How it was run and how it ended. |
| `argv` | The program and its arguments, as started. |
| `warnings` | For example that the engine version is not in the flag table. |

Output lines are data: the adapter never runs, evaluates or forwards them anywhere else.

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
