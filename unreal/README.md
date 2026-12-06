# unreal

Run Unreal Engine build tools, commandlets and packaged games under OxidePM, with the standard flags of
the engine version, a time limit and a JSON result.

The adapter provides these interfaces.

- the `unreal` **runtime**: the daemon runs what the adapter describes (it builds first when needed, then
  starts the program). The adapter itself reads no file and starts no process for this.
- the `unreal` **command**: the adapter runs one engine program in its sandbox, keeps its log, stops it at
  the time limit and prints the result.
- `unreal-package` builds, validates, compares and retains packages.
- `unreal-fixture` checks proof markers from commandlets and packaged games.

It has been tested against stand-in programs (`tests/fixtures`), not against a real engine install.

A step-by-step page with runnable examples is
[Build and check an Unreal package](../docs/recipes/build-and-check-an-unreal-package.md).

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
daemon's environment is passed on. The adapter ends the whole group when the program exits, hits
its time limit or the adapter shuts down. The exit code of the command is `0` when the program succeeded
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

## Packages

Run the command from the project working directory. Give it an absolute engine directory outside
the working directory. The project file and archive root must stay inside the working directory.
The defaults are variant `normal`, platform `Linux` and configuration `Development`.

```sh
oxidepm unreal-package build --engine /opt/engine-view --project Sample.uproject --phase all
oxidepm unreal-package status "$package_id"
oxidepm unreal-package build --resume "$package_id"
oxidepm --dry-run unreal-package build --engine /opt/engine-view --project Sample.uproject
```

Each phase makes a separate BuildCookRun call. `build` takes care of compilation, `cook` uses
the build output, and `package` uses the cooked output to stage, pak and archive. Select one
phase to run it on its own. For example, run `--phase cook` with the engine and project, then
run `build --resume "$package_id" --phase package` from the same directory. Keep the project and
its build and cook outputs in place between calls. A resume uses the recorded settings and skips
completed phases.

`--phase all` runs the phases in order and can pause between calls. Each phase has at most
3300 seconds, including the heavy slot, engine lock and conflict retries. The invocation budget
defaults to 3500 seconds. `--budget SECS` accepts 0 to 3600 and caps work at 3500 seconds to leave
time for shutdown and the reply. A zero budget reserves a run without starting a phase.
A phase that reaches its time limit is recorded as `phase_timeout`. Resume to retry it.
A failed phase stops the run. Exit code 0 covers success and a resumable pause. Exit code 1
indicates a failed phase or a partial validation. Exit code 2 indicates a refused request. Check `paused` and `next_phase`
in the JSON result to see whether to resume. A dry run prints each planned argument list without
creating files. A new run preview uses `COMMIT8` in the archive path because Git runs only during
the actual build.

By default archives go in `.oxidepm/unreal/archives/YYYYMMDD-HHMMSS-COMMIT8`. Override the
root with `--archive-root DIR`. The name uses UTC and the first eight digits of the commit hash,
or `nogit` outside a Git repository. If the name is already taken, the next available UTC second
is used. Run state is in the adapter's private `unreal/packages` state directory. The status
command reads it while a phase is running.

A successful package phase writes `package-manifest.json` beside the archived output. It records
the schema and version, package ID, project path, commit and dirty flag captured at the start of the run,
engine version, variant, platform, configuration, phase arguments, completion times and exit
codes, and the flag table row and warnings. Times are Unix milliseconds. The verb writes the
manifest once and prints an evidence snippet with the manifest path and SHA-256 checksum for
manual attachment to the ledger.

The BuildCookRun skip flags in `src/flags.json` still need verification against a real engine.
Daemon integration tests use a fake engine. A real package is an owner step.

### Low-end (SM5) package

Supply the low settings in your own file inside the project. The adapter uses that file's
complete contents for the build, cook and package phases.

```sh
oxidepm unreal-package build --engine /opt/engine-view --project Sample.uproject \
  --variant sm5-low --low-config Config/LowSettings.ini
oxidepm --dry-run unreal-package recover
oxidepm unreal-package recover
```

The default target is `Config/DefaultEngine.ini`. Use `--swap-target Config/Other.ini`
to replace a different `.ini` file in the project's `Config` directory. Relative target
paths start at the directory containing the `.uproject`. Relative low-config paths start
at the working directory. Both files must be distinct regular files inside the project and
at most 4 MiB each. The target itself must be a regular file with ordinary
permissions and no world write access. Its resolved parent directory must be writable and stay under `Config`. A resumed run uses the original
config paths and checksums.

Before replacing the target, the adapter saves a checked copy in
`PROJECT/.oxidepm/unreal/backup/SWAP_ID/original.ini` and records it in the private adapter
state directory at `unreal/swaps/SWAP_ID.json`. A normal finish, phase failure, timeout,
panic or adapter shutdown restores the original bytes and permissions. The adapter removes
the journal and backup after verification. The package result reports the swap ID and
restore status. The archive name ends in `-sm5low` and its manifest records the variant,
restore status and both SHA-256 checksums.

If the adapter is killed, the next package build checks for interrupted swaps before
starting. Run `oxidepm unreal-package recover` from the affected project to recover
without starting a build. A dry run lists the checks without writing files.
Recovery uses the adapter's process identity and private lock to leave active swaps alone.

If the target's checksum differs from both expected values, or the backup fails verification,
the adapter reports a blocked restore and keeps the files for inspection. A package with a
blocked restore reports `ok: false` and `fail_kind: restore_blocked`, even if UAT succeeded.
Compare the reported paths and checksums. If the backup matches the original checksum,
save any edits you want to keep, copy the backup over the target by hand, and run recovery
again to verify the target and remove the backup and journal.

### Checking a package

A build that reaches the archive runs `validate` as its final phase, after restoring any
temporary project config. A failed or partial validation gives the build exit code 1.
If the work budget runs out during validation, resume the run to finish checking the same
archive. Use the standalone commands to check an existing archive or verify its files later.

```sh
oxidepm unreal-package validate Archive --variant sm5-low --project Sample.uproject \
  --expect-pak SampleGame-Linux.pak --min-pak-kib 1 --shader-marker CUSTOM_SM6_MARKER
oxidepm unreal-package verify Archive
```

The archive must be inside the working directory. Validation uses the manifest's variant
when available and defaults to `normal`. You can repeat `--expect-pak` and `--shader-marker`.
A dry run inspects the archive without writing either report file. Git is skipped in a dry run.

| Check | What it reports |
| --- | --- |
| Archive walk | `archive_walk` reports file counts, including files over 64 GiB. The walk refuses symlinks (`symlink_in_package`), special files (`unsupported_entry`), and more than 200,000 entries (`too_many_entries`). It uses `archive_busy` when another command holds the archive, `archive_read` for a read error and `unusable_name` for path components with a leading dash, newline, or backslash. |
| Pak files | `paks` counts `.pak`, `.utoc` and `.ucas` files under any `Content/Paks` directory. `no_pak` means there were none. `pak_too_small` means a `.pak` was below the configured minimum, which defaults to 1 KiB. `missing_pak` names an absent exact filename. `incomplete_iostore` names a `.utoc` without a same-stem `.ucas` alongside it. |
| Shader markers | `shader_markers` reports a clean scan. `sm6_marker` lists the file and marker for up to 20 hits. `shader_read` means a scan failed to read a file. |
| Freshness | `freshness` compares the newest package file mtime with the current Git commit's committer time. `stale_package` means that mtime was earlier. `commit_mismatch` means the recorded commit differs from the current HEAD. A dirty tree recorded in the manifest produces the `dirty_tree` warning. |
| Evidence | `checksums` reports a written or matching list. `checksum_read` and `checksum_write` report I/O errors. `checksum_conflict` and `validation_conflict` preserve a differing existing list or report. `manifest_read` reports an unreadable or invalid package manifest. |

The shader check is crude. For `sm5-low`, it looks for `SM6` in filenames regardless of case.
It also searches the first 64 KiB of `.ushaderbytecode`, `.upipelinecache`, `.ini` and `.json`
files for the exact bytes `SF_VULKAN_SM6`, `PCD3D_SM6` and `SF_D3D12_SM6`. Custom markers
use the same byte search for either variant. The check cannot see inside compressed shader
libraries, past the first 64 KiB, or find an SM6 shader that uses none of the scanned markers.

Freshness uses the `--project` file or the project path and commit in the package manifest.
Pass `--project` when validating an older manifest without a project path. Missing provenance
or unavailable Git produces a `SKIP` with a reason. The verdict is `PASS` (exit 0),
`FAIL` (exit 1), or `PARTIAL PASS` (exit 1) when a check was skipped and none failed.
The JSON result lists check statuses and codes. Displayed names have control characters
removed and use at most 200 characters. Large failure lists include an omitted count.

`SHA256SUMS` lists SHA-256 hashes in relative path order. Hashing streams each regular payload
file from beginning to end. The three archive records at the root, `package-manifest.json`,
`SHA256SUMS` and `validation.json`, are excluded. The latter stores the verdict and the
SHA-256 of `SHA256SUMS`, so including it would make the list depend on its own hash.
The adapter publishes each file once and reuses an identical existing file.

`sha256sum -c SHA256SUMS` can check the hashes from inside the archive. Use
`oxidepm unreal-package verify Archive` to also check completeness. It reports
`changed_file`, `missing_file` and `extra_file`, and exits 1 on a difference.
Keep the archive unchanged while running validation or verification.

Validation prints an evidence snippet for manual attachment to the ledger. Compare its
checksum to the SHA-256 of the list when checking previously recorded evidence.

```json
{"kind":"manifest","ref":"Archive/SHA256SUMS","checksum":"<sha256 of SHA256SUMS>"}
```

### Keeping and deleting packages

Run retention from the project directory. The archive root must be an existing
directory within it, with no symbolic links in the path. A package archive is a
direct child directory with a package archive name and a valid
`package-manifest.json`. Other entries are shown as foreign and left untouched.

Retention keeps the newest three packages by the manifest's creation time, with
archive names breaking ties. Set `--keep-last` to a number from 1 to 100 when
planning. It also keeps archives named in an optional `KEEP` text file at the
archive root. Put one archive folder name per line and use `#` for comments.

A `NEEDED` marker also keeps an archive. Use
`oxidepm unreal-package retain need ID_OR_NAME` to mark it and
`oxidepm unreal-package retain unneed ID_OR_NAME` to clear it. The default root
is `.oxidepm/unreal/archives`. For a package ID with saved build state, the
command uses that build's archive root. Use `--archive-root DIR` to name a root
explicitly.

Run these commands in order. Copy the plan ID from the first command and the
approval ID from the second. Run the printed approval command in a terminal
before applying the plan.

```sh
oxidepm unreal-package retain plan --archive-root .oxidepm/unreal/archives --keep-last 3
oxidepm unreal-package retain request PLAN_ID
oxidepm approvals approve APPROVAL_ID
oxidepm unreal-package retain apply PLAN_ID --approval APPROVAL_ID
```

`plan` is the dry run. It saves the plan in the adapter's private state and
shows each candidate's size, file count and the combined size. Use `retain list
--archive-root DIR` to see what the default policy keeps, would delete or
leaves untouched without saving a plan. For an unsaved preview with a custom
`--keep-last`, add the global `--dry-run` flag to `retain plan`.

A plan expires after 30 minutes. Make a new plan and request a fresh approval if
the directory listing, candidates, or protections change. Each approval is
single-use and tied to the saved plan. Apply checks protections again before
deleting each archive and records the outcome in the adapter's private state.
Archive changes stay inside the archive root, and symbolic links are never
followed during deletion. Keep the archive tree in place while apply is running.

## Fixtures and package comparison

Run these commands from the project directory. Each TOML spec must stay within
that directory and can be up to 64 KiB. Use the global `--dry-run` flag to
validate a spec and display a read-only plan.

### Proof fixtures

```sh
oxidepm --dry-run unreal-fixture run fixture.toml
oxidepm --json unreal-fixture run fixture.toml
```

Use [fixture-sample.toml](examples/fixture-sample.toml) as a starting point. It
runs a packaged game once per input profile. The example uses the fake
packaged game's marker variable. For your game, use the arguments and markers
it emits for its own input profiles.

| Row field | Meaning |
| --- | --- |
| `unreal = "game"` | Use `exe` to name a packaged game executable inside the project directory. |
| `unreal = "editor-cmd"` | Supply an absolute `engine` directory, a `project` path to a `.uproject` within the project directory, and a `commandlet` name. The commandlet uses the shared heavy slot and engine lock. |
| `timeout_secs` | Allow 1 to 3300 seconds per row invocation, including commandlet admission and retries. All invocations share a 3500-second execution budget. |
| `dir`, `argv`, `env` | Optionally choose a run directory within the project, append arguments to the standard Unreal flags, and add child variables. Resolve relative paths from the project directory. |
| `profile` | List the profiles to run. Each profile adds `extra_argv` and can override row variables allowed by the environment policy. |

Each child starts with Unreal's small environment. Fixture variables are
explicit additions. Shell startup, loader, and runtime variables such as
`BASH_ENV`, `LD_PRELOAD`, and `DOTNET_NOLOGO` are reserved. Unreal manages
the project, commandlet and log switches.

Declare required markers with `must` and forbidden markers with `must_not`.
Use `count` for matching-line counts and `order` for the order of first
matches. Each invocation needs a `must` check. Expectations can apply to
specific rows or a named profile. See “Proof runs” in the Runs
README for the common expectation syntax.

Read the `verdict` and each row's `failures` in the JSON result. A marker
failure names its expectation. The `summary` path points to a versioned
Runs summary with checksums and paths for the captured logs. Exit status
`0` means the checks passed, `1` means a row failed, and `2` means the
request or evidence write failed.

**The highest proof level here is `bot-proven`.** It records what the
headless runs and their logs showed. For a human acknowledgement on a Runs
proof record, see `runs-proof ack` in the Runs README.

### Paired package timing

```sh
oxidepm --dry-run unreal-package compare compare.toml
oxidepm --json unreal-package compare compare.toml
```

See [compare-sample.toml](examples/compare-sample.toml). Both game
executables must resolve inside the project directory. The comparison runs
baseline then candidate in each round, with the same optional `args`. It
defaults to three rounds and accepts 1 to 20. Set `timeout_secs` to 1 to
1500 seconds per arm. An optional `ok_marker` requires literal text on a
captured log line from every run.

Read `runs` for elapsed milliseconds, logs, and host observations. The
sandbox reports unavailable observations as `null`. Setting `max_load`
requires host load, available memory, and free swap observations for each
run. The sandbox's unavailable host readings therefore make a comparison
with an explicit ceiling inconclusive.

| Verdict | Exit status | Meaning |
| --- | --- | --- |
| `noise` | 0 | The difference falls within the noise threshold or the timing ranges overlap. |
| `real-slower` | 1 | The candidate is slower beyond the threshold and the ranges are disjoint. |
| `real-faster` | 0 | The candidate is faster beyond the threshold and the ranges are disjoint. |
| `inconclusive` | 3 | An arm failed, runs were interrupted, host load exceeded the ceiling, or required observations were unavailable. Read `reason`. |

The `noise_pct` floor defaults to 5 percent. See “Reading a timing verdict” in the
Runs README for the median, spread, and overlap rules.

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
- **network: none.** **Environment: fixture additions come from the spec.** **Daemon access: read.** Retention uses the daemon inbox to request and claim approvals.
- **memory: 512 MiB** for the adapter and what it starts.

The runtime part needs none of this: the daemon runs the steps itself.

## Not covered yet

- A run against a real engine install: the flag table is checked against the stand-ins, not against
  UnrealBuildTool, the automation tool or a cook.
- Engine programs that need to write outside the project directory (see the write limit above).
- The process group is the adapter's own; the daemon's reaper is not used by the command yet.
