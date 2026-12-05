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
run against a live site.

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
migration notice. Those aliases are removed in 0.6.0.

Integration-tested against fake SSH. Real-host verification is pending.
