# Move from deploy and diff to runs-remote

The `deploy` and `diff` verbs of the `deploy` adapter are replaced by
`oxidepm runs-remote deploy` and `oxidepm runs-remote diff`. The old verbs still
work in this release and print a migration notice, and they are removed in
0.7.0. OxidePM is Linux only.

This page uses the `runs-remote` adapter (see the
[runs-remote README](../../runs-remote/README.md)) with OxidePM 0.5.0-rc.3 or
later for the approval inbox. Import and enable it with
`oxidepm adapter import` and `oxidepm adapter enable runs-remote`.

Sample output on this page comes from a run of the container suite. Project
paths are shown as `/work/NAME`.

## The notice

Every call of an old verb prints this notice on stderr and adds it to the
`--json` result as `notice`. The notice names the replacement and the release
that removes the alias.

```sh
# example: deploy-migration
# expect: exit 0, text removed in 0.7.0
oxidepm --dry-run deploy app.example --cwd /srv/app --branch main
```

```text
deploy and diff are replaced by `oxidepm runs-remote deploy` and `oxidepm runs-remote diff`; this alias is removed in 0.7.0
["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a","--","app.example","cd '/srv/app' && git pull origin -- 'main'"]
["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a","--","app.example","'oxidepm' restart 'all'"]
```

## What changes

| | `deploy` and `diff` (old) | `runs-remote deploy` and `diff` (new) |
| --- | --- | --- |
| Deploy starts | At once, unless you pass `--dry-run`. | With no flag it prints an offline plan and contacts nobody. |
| Approval | None. | `--request` asks for one. A person approves it in a terminal. `--approval ID` applies it once. |
| Record | None. | An append-only deploy record with the previous commit and the outcome. |
| Changed target | — | A changed host, option or remote commit needs a new approval. |
| Several deploys | — | Approved deploys run one at a time, so their records stay in order. |
| SSH options | Batch mode, a ten-second connect timeout, strict host-key checking and no agent forwarding. | The same strict SSH options. |
| Diff | Reads recent commits, the working tree status and the diff stat. | The same reads, with `GIT_OPTIONAL_LOCKS=0`, still without an approval. |

The options are the same: `--cwd`, `--branch`, `--restart TARGET`, `--post CMD`
and `--remote-bin PATH` for deploy, and `--cwd` and `--count` for diff. Without
`--branch`, the plan includes a step that resolves the branch on the host. The
first failed step of an approved deploy ends the run and prints a manual
recovery command. That command restores the Git checkout. Recover any
post-deploy effects or process changes separately.

## Old and new commands

| Old | New |
| --- | --- |
| `oxidepm deploy app.example --cwd /srv/app --branch main` | `oxidepm runs-remote deploy app.example --cwd /srv/app --branch main` (plan only) |
| (no approval step) | `oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --request` |
| (no approval step) | `oxidepm approvals approve ID` |
| (the old call applied the deploy itself) | `oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --approval ID` |
| `oxidepm --dry-run deploy app.example --cwd /srv/app` | `oxidepm runs-remote deploy app.example --cwd /srv/app` |
| `oxidepm diff app.example --cwd /srv/app --count 5` | `oxidepm runs-remote diff app.example --cwd /srv/app --count 5` |

## Look at the new plan

The new deploy prints its plan without contacting the host. Compare the commands
with the old preview above: the SSH options differ as the table says.

```sh
# example: deploy-migration
# expect: exit 0, text dry run (default)
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main
```

```text
deploy app.example /srv/app
["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a","--","app.example","cd '/srv/app' && git pull origin -- 'main'"]
["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a","--","app.example","'oxidepm' restart 'all'"]
Plan digest: 6a314397f2ddbccedeb33a679555bc7dc1a21844c8950385a0fc82d12343bdbf
dry run (default); add --request
```

Ask for the approval, approve it in a terminal and apply it. Repeat the same
target options in the request and in the apply. The request reads the remote
commit and the working tree status, so it contacts the host.

```sh
# not run: needs an SSH host; the remote-deploy scenario of the container suite runs the request, approval and apply against a stand-in SSH client
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --request
oxidepm approvals approve APPROVAL_ID
oxidepm runs-remote deploy app.example --cwd /srv/app --branch main --approval APPROVAL_ID
```

Inspect a checkout with the new diff. It reads only, so it needs no approval.

```sh
# not run: needs an SSH host; the deploy-alias scenario of the container suite compares the old and new diff against a stand-in SSH client
oxidepm runs-remote diff app.example --cwd /srv/app --count 5
```

## Move your scripts

1. Replace `oxidepm diff HOST ...` with `oxidepm runs-remote diff HOST ...`.
2. Replace each `oxidepm deploy HOST ...` in a script or a cron job with the
   plan, request, approve and apply sequence, and have a person approve at a
   terminal. An approval cannot be given from a pipe or by an agent.
3. Keep the old verbs only until you upgrade to 0.7.0, which removes them.

See [Publish docs](publish-docs.md) and
[Deploy to a Batocera device](deploy-to-a-batocera-device.md) for the other
approved remote actions.

## What is proven

- The old verbs with the notice, and the new plan, request, approval, apply and
  record: `container-tested` on x86_64 against a stand-in SSH client (the
  remote-deploy and deploy-alias scenarios of the container suite, and the
  examples above), and `integration-tested` in the workspace tests.
- Against a real deploy host: not yet verified on a real deploy host.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.
