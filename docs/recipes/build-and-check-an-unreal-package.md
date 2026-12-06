# Build and check an Unreal package

`unreal-package` runs the build, cook and package phases of an Unreal project
with the standard flags for your engine version, then validates the archive,
writes a manifest and a checksum list, and can keep only the packages you still
need. A low-end (SM5) variant swaps in your own settings file for the run and
restores the original afterwards.

OxidePM is Linux only. This page uses the `unreal` adapter (see the
[Unreal README](../../unreal/README.md)) with OxidePM 0.5.0-rc.3 or later for
the approval inbox. Import and enable it first with `oxidepm adapter import` and
`oxidepm adapter enable unreal`. The examples use a generic project named
`SampleGame` and an engine view at `/opt/engine-view`. Run every command in the
project directory. The engine path must be absolute and outside it.

**The container suite has no Unreal engine.** It runs these commands against
stand-in engine programs. Sample output below comes from that run, so it shows
the stand-in's log lines, not a real build. Read the proof section.

Run IDs, hashes, timestamps and archive names differ on every run, and project
paths are shown as `/work/NAME`.

## Set up the project

The adapter's package state and logs live under `.oxidepm/` in the project.
Ignore that directory in Git, or the validation reports a dirty tree. This page
uses a throwaway project with two settings files: the engine settings, and the
low settings that the SM5 variant swaps in.

```sh
# example: unreal-package
echo '{}' > SampleGame.uproject
mkdir Config
printf '[Fixture]\nQuality=High\n' > Config/DefaultEngine.ini
printf '[Fixture]\nQuality=Low\n' > Config/LowSettings.ini
echo '.oxidepm/' > .gitignore
git init --quiet --initial-branch=main
git add .gitignore SampleGame.uproject Config
git commit --quiet -m "Add the sample project"
```

## Build, cook and package

Each phase makes its own BuildCookRun call: `build` compiles, `cook` uses the
build output, and `package` stages, paks and archives the cooked output. The
last step, `validate`, runs after the package phase. Every phase takes the
shared heavy slot and the lock for the engine directory, because
UnrealBuildTool names its mutex from the engine path. A preview prints each
planned argument list and creates no files. The lines are long, so this example
cuts each line to 120 characters.

```sh
# example: unreal-package
# expect: exit 0, text dry run
oxidepm --dry-run unreal-package build --engine /opt/engine-view --project SampleGame.uproject | cut -c1-120
```

```text
unreal-package: warning: The BuildCookRun skip flags have only been checked with fixtures and still need verification against a real engine.
package pkg-1796531845331-4c65cb (dry run)
archive: /work/unreal-package/.oxidepm/unreal/archives/20261206-043725-COMMIT8
build: ["/opt/engine-view/Engine/Build/BatchFiles/RunUAT.sh","BuildCookRun
cook: ["/opt/engine-view/Engine/Build/BatchFiles/RunUAT.sh","BuildCookRun"
package: ["/opt/engine-view/Engine/Build/BatchFiles/RunUAT.sh","BuildCookR
validate: inspect the completed archive
```

Run all phases. By default the archive goes under
`.oxidepm/unreal/archives/YYYYMMDD-HHMMSS-COMMIT8` (UTC time and the first eight
digits of the commit). Each phase has at most 3300 seconds. The call has a
budget of 3500 seconds and pauses between phases when the budget runs out, with
exit code 0. Check `paused` and `next_phase` in the `--json` result, and
continue with `oxidepm unreal-package build --resume PACKAGE_ID` from the same
directory. A failed phase stops the run and exits 1.

```sh
# example: unreal-package
# expect: exit 0, verdict PASS
oxidepm unreal-package build --engine /opt/engine-view --project SampleGame.uproject --phase all
```

```text
package pkg-1796531845350-a614bd
archive: /work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6
unreal-package: warning: The BuildCookRun skip flags have only been checked with fixtures and still need verification against a real engine.
unreal-package: starting build
build: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845372642749-1406-1.log
unreal-package: starting cook
cook: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845402373912-1406-3.log
unreal-package: starting package
package: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845432106374-1406-5.log
manifest: /work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6/package-manifest.json
{"checksum":"feeb6e1f9994151a2b6100e86151d93d0e48e52a1275ffe29b1ea3d21091963d","kind":"manifest","ref":"/work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6/package-manifest.json"}
unreal-package: starting validate
PASS archive_walk: 1 files, 0 over 64 GiB
PASS paks: 1 package files
PASS freshness: package mtime is at least the commit time
PASS checksums: checksum list is ready
PASS
{"checksum":"3a078459d021e0668c4d65d04cb681b312f7b01905045e1f9bf487b056b9f4f2","kind":"manifest","ref":"/work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6/SHA256SUMS"}
```

A successful package phase writes `package-manifest.json` next to the archived
output, with the project, the commit and dirty flag from the start of the run,
the engine version, the variant, platform, configuration, phase arguments and
exit codes. The call prints an evidence line with the manifest path and its
SHA-256 for you to attach to a record.

## Check an archive

`validate` runs as the last phase. Run it again on any archive, or check the
files later with `verify`. Validation walks the archive (symbolic links and
special files are refused), counts the `.pak`, `.utoc` and `.ucas` files, scans
for shader markers, compares the newest file time with the commit time, and
writes `SHA256SUMS` and `validation.json`. You can repeat `--expect-pak` and
`--shader-marker`. The verdict is `PASS` (exit 0), `FAIL` (exit 1), or
`PARTIAL PASS` (exit 1) when a check was skipped and none failed.

```sh
# example: unreal-package
# expect: exit 0, verdict PASS
archive=$(ls -d .oxidepm/unreal/archives/* | tail -1)
oxidepm unreal-package validate "$archive" --project SampleGame.uproject \
  --expect-pak SampleGame-Linux.pak --min-pak-kib 1
```

```text
PASS archive_walk: 1 files, 0 over 64 GiB
PASS paks: 1 package files
PASS freshness: package mtime is at least the commit time
PASS checksums: checksum list is ready
PASS
{"checksum":"3a078459d021e0668c4d65d04cb681b312f7b01905045e1f9bf487b056b9f4f2","kind":"manifest","ref":"/work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6/SHA256SUMS"}
```

`verify` also checks completeness. It reports `changed_file`, `missing_file`
and `extra_file`, and exits 1 on a difference. `sha256sum -c SHA256SUMS` from
inside the archive checks the hashes alone. Keep the archive unchanged while
either runs.

```sh
# example: unreal-package
# expect: exit 0, verdict PASS
archive=$(ls -d .oxidepm/unreal/archives/* | tail -1)
oxidepm unreal-package verify "$archive"
(cd "$archive" && sha256sum -c SHA256SUMS)
```

```text
PASS archive_walk: 1 files, 0 over 64 GiB
PASS checksums: archive matches SHA256SUMS
PASS
Linux/SampleGame/Content/Paks/SampleGame-Linux.pak: OK
```

## Build the low-end (SM5) variant

Give the variant your own settings file inside the project. For the build, cook
and package phases the adapter replaces `Config/DefaultEngine.ini` (change the
target with `--swap-target`) with the complete contents of that file. Before it
does, it saves a checked copy under `.oxidepm/unreal/backup/` and records the
swap in its private state. A normal finish, a failed phase, a timeout or an
adapter shutdown restores the original bytes and permissions. The archive name
ends in `-sm5low` and its manifest records both checksums.

```sh
# example: unreal-package
# expect: exit 0, verdict PASS
oxidepm unreal-package build --engine /opt/engine-view --project SampleGame.uproject \
  --variant sm5-low --low-config Config/LowSettings.ini
test -z "$(git status --short)" && echo "Config restored, worktree clean"
```

```text
package pkg-1796531845543-753b31
archive: /work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6-sm5low
unreal-package: warning: The BuildCookRun skip flags have only been checked with fixtures and still need verification against a real engine.
unreal-package: starting build
build: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845588456676-1551-1.log
unreal-package: starting cook
cook: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845617369074-1551-3.log
unreal-package: starting package
package: done
log: /work/unreal-package/.oxidepm/unreal/logs/uat-1796531845647222642-1551-5.log
manifest: /work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6-sm5low/package-manifest.json
{"checksum":"0c70b49d2f931767bd3cea2fee0a9440218a1909033ec057748da0824f2aefdd","kind":"manifest","ref":"/work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6-sm5low/package-manifest.json"}
unreal-package: starting validate
shader check: crude (file names and the first 64 KiB of shader and config files); it cannot see inside compressed shader libraries
PASS archive_walk: 1 files, 0 over 64 GiB
PASS paks: 1 package files
PASS shader_markers: no selected markers found
PASS freshness: package mtime is at least the commit time
PASS checksums: checksum list is ready
PASS
{"checksum":"3a078459d021e0668c4d65d04cb681b312f7b01905045e1f9bf487b056b9f4f2","kind":"manifest","ref":"/work/unreal-package/.oxidepm/unreal/archives/20261206-043725-4cfeeec6-sm5low/SHA256SUMS"}
Config restored, worktree clean
```

For `sm5-low`, validation looks for `SM6` in file names and for the exact bytes
`SF_VULKAN_SM6`, `PCD3D_SM6` and `SF_D3D12_SM6` in the first 64 KiB of
`.ushaderbytecode`, `.upipelinecache`, `.ini` and `.json` files. That check is
crude: it cannot see inside compressed shader libraries or past 64 KiB.

If the adapter is killed during a swap, the next package build recovers it
before it starts. To recover without a build, run `oxidepm unreal-package
recover` from the project.

```sh
# not run: needs an adapter that was killed mid-swap; the unreal-recovery scenario of the container suite does this
oxidepm --dry-run unreal-package recover
oxidepm unreal-package recover
```

## Keep the packages you need

Retention keeps the newest three packages by manifest time, anything named in a
`KEEP` file at the archive root and anything marked `NEEDED`
(`oxidepm unreal-package retain need ID_OR_NAME`, and `unneed` to clear it).
The plan is a dry run that saves itself, so list the candidates, then request
an approval for that plan and approve it in a terminal. A plan expires after 30
minutes, and apply checks the protections again before it deletes each archive.
This example keeps only the newest package.

```sh
# example: unreal-package
# expect: exit 0, text candidate
oxidepm unreal-package retain plan --archive-root .oxidepm/unreal/archives --keep-last 1
```

```text
kept "20261206-043725-4cfeeec6-sm5low" (among the newest packages)
candidate "20261206-043725-4cfeeec6": 5662 bytes, 4 files (outside the newest set, KEEP and NEEDED)
total: 1 candidate folders, 5662 bytes
plan ret-1796531845732-aad325
```

```sh
# example: unreal-package
# expect: exit 0, text approval
oxidepm unreal-package retain request PLAN_ID
```

```text
approval apr_ea8c92b6811b867a954fc3bfd37538b1
oxidepm approvals approve apr_ea8c92b6811b867a954fc3bfd37538b1
```

```sh
# example: unreal-package
# expect: exit 0, text approved
oxidepm approvals approve APPROVAL_ID
```

```text
Approval:    apr_ea8c92b6811b867a954fc3bfd37538b1
State:       pending
Requester:   adapter:unreal (via adapter)
Kind:        unreal.retention
Subject:     retention ret-1796531845732-aad325 (1 folders, 0.00 GiB)
SHA-256:     bcc667fcbce47e94a5e470b4a54c190b01d90a33ac74bad4cfc7196a894358fe
Purpose:     Delete the package archives in the retention plan
Created:     2026-12-06T04:37:25.759349600Z
Expires:     2026-12-06T04:47:25.759349600Z

Type 'approve' to confirm: approve
apr_ea8c92b6811b867a954fc3bfd37538b1 approved
```

```sh
# example: unreal-package
# expect: exit 0, text deleted
oxidepm unreal-package retain apply PLAN_ID --approval APPROVAL_ID
ls .oxidepm/unreal/archives
```

```text
deleted 20261206-043725-4cfeeec6: 5662 bytes, 4 files
20261206-043725-4cfeeec6-sm5low
```

## Compare two packages

`compare` alternates a baseline and a candidate packaged game for three rounds
by default (1 to 20) and reads the timing with the same rules as
[Runs](../../runs/README.md#reading-a-timing-verdict): the verdicts are `noise`,
`real-slower` (exit 1), `real-faster` and `inconclusive` (exit 3). Point the two
executables at your packaged builds. In the suite, `Baseline.sh` and
`Candidate.sh` are stand-in games that print the marker.

```toml
# example: unreal-compare
# file: compare.toml
name = "package-startup"
baseline_exe = "Baseline.sh"
candidate_exe = "Candidate.sh"
timeout_secs = 5
noise_pct = 5
ok_marker = "FIXTURE_MARKER: PASS"
args = ["-nullrhi"]
```

```sh
# example: unreal-compare
# expect: exit 0, verdict noise
oxidepm unreal-package compare compare.toml
```

```text
comparison package-startup noise
host load not measured
```

Host load is not available inside the sandbox, so the result says `host load
not measured`. Setting `max_load` in the spec then makes the comparison
`inconclusive`.

## What is proven

- Build, cook, package, validate, the SM5 swap and restore, retention with an
  approval, and the comparison: `container-tested` on x86_64 against stand-in
  engine programs and a stand-in game, by the unreal scenarios of the container
  suite and by the examples on this page, and `integration-tested` in the
  workspace tests.
- Against a real Unreal engine and a real package: `owner-seen` (real Unreal
  engine and package) still to do. The BuildCookRun skip flags in the flag
  table have only been checked with the stand-ins and still need verification
  against a real engine, and engine programs that write outside the project
  fail under the write limit.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Gate a release](gate-a-release.md) for the release checklist.
