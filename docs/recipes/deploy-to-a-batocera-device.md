# Deploy to a Batocera device

`runs-remote device` synchronizes a local package folder to one dedicated
directory on a Batocera device over SSH and starts the program there. It shows
a plan first, including the files rsync would delete, and it changes the device
only after a person approves that exact plan.

OxidePM is Linux only. This page uses the `runs-remote` adapter (see the
[runs-remote README](../../runs-remote/README.md)) with OxidePM 0.5.0-rc.3 or
later for the approval inbox. Import and enable it first with
`oxidepm adapter import` and `oxidepm adapter enable runs-remote`. The adapter
uses your own SSH configuration and agent: use an SSH alias with a known host
key. The local machine and the device need rsync with protected arguments.

**This page has not been run against a device.** Read the proof section
before you rely on it.

## Write the profile

**Unverified example.** The launcher, display check and display restart
commands below are placeholders. Replace them with the commands your device
uses, and test them by hand over SSH first.

Save the profile in the project. It can be up to 8 KiB, and its values must not
contain control characters. The package folder must also be inside the
project. It may hold up to 50,000 regular files and 20 GiB, and symbolic links
are refused. Use up to 20 relative rsync exclude patterns without `..`.

```toml
# example: batocera-profile
# file: device.toml
name = "demo-game"
profile = "batocera"
host = "batocera-device"
base = "/userdata/deploy"
dest = "demo-game"
package_dir = "build/package"
launcher = ["/userdata/scripts/start-package", "--fullscreen"]
display_check = ["/userdata/scripts/check-display"]
display_restart = ["/userdata/scripts/restart-display"]
pid_file = ".oxidepm/run.pid"
log_seconds = 20
exclude = ["cache/"]
# owner = "player:games"
```

- `base` is an absolute, normalized path and `dest` is a relative path
  strictly under it, at least two levels below `/`. Neither may contain `..`
  or control characters. Keep the device path and its contents stable during
  the deploy.
- The launcher gets the destination as its last argument. It should start the
  program, return, and write a `PID PGID STARTTICKS` record at `pid_file`,
  relative to the destination.
- A display check returns 0 for healthy and 1 for dead. A dead display gets
  one restart if you configured one. Any other check error fails the run.
- `log_seconds` is the kernel log window, from 0 to 120 seconds. The adapter
  samples `dmesg` before the launch and after the window, so the device account
  needs permission to read it.
- `owner`, when set, changes ownership after the transfer and the last path
  check.

## Check the profile locally

Create the package folder. The command then validates the profile and the
package locally, and makes its first remote call, a read-only rsync dry run.

```sh
# example: batocera-profile
mkdir -p build/package
echo "game data" > build/package/game.bin
```

The suite runs the plan in a container that has no device and no SSH host.
There `ssh` is a test stand-in that accepts only its own fixture host, so the
command stops at that first rsync step and exits 1. The output below shows only
that the adapter accepted the profile and the package folder before it made a
remote call. It is not a deploy and not a plan from a device.

```sh
# example: batocera-profile
# expect: exit 1, text rsync dry run failed
oxidepm runs-remote device device.toml
```

```text
rsync dry run failed (exit Some(12)) expected the fixture host
```

## Plan, request, approve and apply

On a real device, the default command and the global `--dry-run` use read-only
rsync and SSH checks. The plan shows the counts of changes and the first 50
names that rsync would delete. Each approval covers the package, the
destination, the commands, the stop option and the itemized rsync listing, and
applying repeats the preview before it claims the approval once. Request a new
approval if the package or the preview changes. Use `--stop-previous` in both
commands if you want it. Back up anything you want to keep before you approve
a deletion.

```sh
# not run: needs a Batocera device; the suite has no device and no SSH host
oxidepm runs-remote device device.toml
oxidepm runs-remote device device.toml --request --stop-previous
oxidepm approvals approve APPROVAL_ID
oxidepm runs-remote device device.toml --approval APPROVAL_ID --stop-previous
```

The stop option checks the launcher's PID record against the Linux process
start time and group. A missing or invalid record skips stopping. Otherwise the
adapter sends TERM to the validated group, waits up to five seconds and can
send KILL if the same process still identifies the group. The adapter checks
the resolved destination after the dry run and just before and after the
transfer, and a symbolic link that resolves outside `base` fails the check.

The private kernel log is `device/RUN_ID/kernel.log` under the adapter's state
directory, capped at 1 MiB. The result gives its path, the stop and display
outcomes and the preview's deletion counts.

## Owner check list

After the first run on a device, check these things by hand before you try a run
that stops a previous program:

1. The expected files arrived in the destination folder.
2. The excluded files and the neighboring directories are intact.
3. The program launched.
4. The PID record at `pid_file` holds the process you expect.
5. The display outcome in the result matches what the screen shows.
6. The kernel log has no errors from the launch.

## What is proven

- The profile and package checks: the example above reaches the first rsync
  call in the container suite, with no device.
- The plan, request, approval and apply steps, the stop option, the display
  restart and the path checks: `integration-tested` against a fake device. The
  result reports `integration-tested (fake device)`. They are not
  container-tested.
- On a real device: `owner-seen` (real Batocera device) still to do. The proof
  level `owner-seen` is reached only after the owner has run it on the device
  and finished the check list above.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Deploy to runs-remote](deploy-to-runs-remote.md) for deploying a Git
checkout and [Publish docs](publish-docs.md) for the same approval steps with a
site.
