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
