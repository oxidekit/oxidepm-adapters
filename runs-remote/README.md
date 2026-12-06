# OxidePM runs-remote adapter

Requires OxidePM 0.5.0-rc.3 or later for the approval inbox.

Use `runs-remote` to deploy to or inspect a Git checkout over SSH. A deploy
pulls the selected branch from `origin`, runs the optional post-deploy command
in the checkout, and restarts the selected processes with remote OxidePM.

```sh
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main
oxidepm runs-remote diff app.example --cwd /srv/app --count 5
```

Deploy defaults to an offline plan. Without `--branch`, the plan includes a
step to resolve the branch remotely. Deploy and diff also support the global
`--dry-run` flag, which shows the planned steps without contacting the host.
Diff reads recent commits, working tree status, and the diff stat without
an approval.

Use `--restart TARGET` to select processes (the default is `all`), `--post CMD`
for a command after the pull, and `--remote-bin PATH` for an alternate
OxidePM executable on the remote host.

## Request and apply a deploy

```sh
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --request
oxidepm approvals approve ID
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --approval ID
```

Replace `ID` with the request ID. The request reads the remote commit and
working tree status and prints the planned commands, the plan digest, and
the commands to approve and apply the request. Approve it in a terminal.
Repeat the same target options when applying. The adapter checks the remote
commit again and claims the approval once. A changed target, option, or
commit needs a new approval. Approval flags require a live invocation and
all calls require a human actor. Approved deploys run one at a time so
their records stay in order.

The deploy record includes the previous commit and the outcome. The first
failed step ends the run and prints a manual recovery command. That command
restores the Git checkout. Recover any post-deploy effects or process changes
separately.

## Docs publish

Use `docs-publish` to send a built documentation folder to an SSH host and
check the site over HTTP after it goes live. Run lint and build through Runs.
The publish plan requires a version 1 `runs-summary` with verdict `PASS` from
each stage. Both summaries must carry the same nonempty `tree_hash`. If the
publish spec sets `tree`, it must match both.

### Make the proof summaries

This example starts with a tracked `docs/index.html` containing the text
`Documentation home`. Run it from the project directory. Set each campaign's
`tree` to the label of the tree being checked and built.

```sh
tree=$(git rev-parse 'HEAD^{tree}')

cat > docs-lint.toml <<EOF
name = "docs-lint"
tree = "$tree"

[[rows]]
id = "lint"
argv = ["sh", "-ec", 'test -s docs/index.html && grep -Fq "Documentation home" docs/index.html && echo LINT OK']
timeout_secs = 30
pass_line = "^LINT OK$"
EOF

cat > docs-build.toml <<EOF
name = "docs-build"
tree = "$tree"

[[rows]]
id = "build"
argv = ["sh", "-ec", 'mkdir -p public && cp docs/index.html public/index.html && echo BUILD OK']
timeout_secs = 60
pass_line = "^BUILD OK$"
EOF

oxidepm runs-campaign start docs-lint.toml &&
oxidepm runs-campaign start docs-build.toml
```

For each completed campaign, use the summary path printed by Runs. The files
live under `runs/summaries/` in the Runs adapter state directory. Copy the two
JSON files into the project as `lint-summary.json` and `build-summary.json`
so the publishing adapter can read them under its own grant.

### Plan, request and apply

Save this as `publish.toml` in the project. Use the same value for `tree` as
in both campaign files, or omit it to require only agreement between the
summaries.

```toml
name = "docs"
host = "docs-host"
site_dir = "public"
remote_base = "/srv/www"
remote_dir = "/srv/www/documentation"
live_wait_secs = 10

[gates]
lint_summary = "lint-summary.json"
build_summary = "build-summary.json"

[[live]]
url = "https://docs.example.org/"
expect = "Documentation home"
status = 200
```

Use an SSH alias from your own SSH configuration. `site_dir` is a directory
within the project with regular files and directories, up to 20,000 files
and 1 GiB. Symbolic links are refused. `remote_dir` is an absolute path
strictly below the absolute `remote_base`. Its parent must already exist.
Supply one to ten HTTP or HTTPS checks with URLs that contain no credentials.
The status defaults to 200. The expected text is a case-sensitive substring
of the first MiB of the response body. The check makes a direct request with
redirects disabled. The wait window is 0 to 120 seconds and defaults to 10.
Checks begin after up to five seconds and retry every five seconds within the
window. Set the window to zero for an immediate check without retries.

```sh
oxidepm runs-remote docs-publish publish.toml
oxidepm runs-remote docs-publish publish.toml --request
oxidepm approvals approve ID
oxidepm runs-remote docs-publish publish.toml --approval ID
```

The default and global `--dry-run` print the site digest, exact commands,
and live checks offline. Replace `ID` with the value from the request. The
approval covers the destination, tree label, file list and contents, commands,
and live checks. Keep the built folder stable through transfer. Changes to
the approved plan require a new request.

The apply call transfers into `remote_dir.next` with rsync. It clears an
older real `remote_dir.prev` directory, moves the current site to
`remote_dir.prev`, and moves `remote_dir.next` into place. If a live check
fails, the call moves the failed site to `remote_dir.bad` and restores
`remote_dir.prev` once when present. The run records `FAIL` with
`rolled_back` on a successful swap back. Move a retained `remote_dir.bad`
folder aside before trying another publish. An interrupted remote command
may require inspecting the destination folders before retrying.

Proof: integration-tested against a fake host and a local web server; not
run against a live site. The page [Publish docs](../docs/recipes/publish-docs.md)
walks through the whole flow.

## What the manifest allows

| Grant | Purpose |
| --- | --- |
| Read-level daemon access scoped to opted-in apps | Request and claim approval through the daemon inbox. The adapter does not access app data. |
| Outbound network | Reach the selected SSH destination and the documentation site's live URLs. |
| Spawn the named program `ssh` | Use the SSH client on the adapter's daemon-provided PATH. |
| Spawn the named program `rsync` | Transfer the built documentation folder over SSH. |
| Spawn the named program `curl` | Check the live documentation site over HTTP or HTTPS. |
| Read files, pass `HOME` and `SSH_AUTH_SOCK`, allow the agent socket | SSH uses the person's own SSH configuration and agent socket. The adapter never reads, copies, or forwards a key file. |
| Write to `$STATE` | Keep the append-only deployment record. |
| 64 MiB of memory | Bound the adapter's memory use. |

SSH uses batch mode, a ten-second connect timeout, and strict host-key
checking. Agent forwarding is disabled. Pathname agent socket rules require
Landlock ABI 9 or later.

The old `deploy` and `diff` verbs keep their existing behavior and print a
migration notice. Those aliases are removed in 0.6.0. See
[Move from deploy and diff to runs-remote](../docs/recipes/deploy-to-runs-remote.md).

Integration-tested against fake SSH. Real-host verification is pending.

## Device deploy

Use `device` to synchronize a local package to a dedicated Batocera directory
over SSH and start it. The **unverified example** below uses placeholder
commands. Replace them with the launcher and display commands for your device.
Use an SSH alias with a known host key. The local machine and device need
rsync with protected arguments.

```toml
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

Save the profile inside the project. The profile can be up to 8 KiB and its
values must be free of control characters. The package must also be inside the
project and may contain up to 50,000 regular files and 20 GiB. Keep symbolic
links out of the package. Use up to 20 relative rsync exclude patterns without
`..`. The launcher gets the destination as its final argument. It should
start the program and return, writing its `PID PGID STARTTICKS` record at
`pid_file` relative to the destination. The default is `.oxidepm/run.pid`.
Display checks return 0 for healthy and 1 for dead. A dead display gets one
restart if configured. Other check errors fail the run. The kernel log
window defaults to 20 seconds and accepts values from 0 to 120.

```sh
oxidepm runs-remote device device.toml
oxidepm runs-remote device device.toml --request --stop-previous
oxidepm approvals approve ID
oxidepm runs-remote device device.toml --approval ID --stop-previous
```

The default invocation and global `--dry-run` use read-only rsync and SSH
checks on the device. The preview shows counts and the first 50 deletion
names. Each approval covers the package, destination, commands, stop option
and itemized rsync listing. Applying repeats the preview before claiming the
approval once. Request a new approval when the package or preview changes.
Use `--stop-previous` in both commands if you want it.

Use an absolute, normalized base below `/` and a relative destination
strictly under it, at least two levels below `/`. Paths cannot contain `..` or control
characters. The adapter checks the resolved destination after the dry run
and immediately before and after transfer. A symlink resolving outside the
base makes the check fail. Rsync applies `--delete` inside the destination.
Keep the device path and contents stable during the deploy. Take a backup of
anything you want to retain before approving deletions.

The stop option checks the launcher's record against the Linux process start
time and group. A missing or invalid record skips stopping. The adapter sends
TERM to the validated group, waits up to five seconds and can send KILL if
the same process still identifies the group. If configured, the ownership
change runs after transfer and the final path check.

The adapter samples `dmesg` before launch and after the capture window. It
uses the starting line count to keep new lines, so kernel ring-buffer rollover
can lose lines. The device account needs permission to read `dmesg`. The private
log is at `device/RUN_ID/kernel.log` under the adapter's state directory and
is capped at 1 MiB. The result includes its path, the stop and display outcomes,
and the preview deletion counts.

The result reports `integration-tested (fake device)`. The proof level
`owner-seen` is reached only after the owner has run it on the device.

The page [Deploy to a Batocera device](../docs/recipes/deploy-to-a-batocera-device.md)
has the same steps with an owner check list.

After the first run, check that the expected files arrived, excluded files
and neighboring directories are intact, and the program launched. Check the
PID record, display outcome and kernel log before trying a run that stops a
previous program.
