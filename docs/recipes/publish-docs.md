# Publish docs

Runs checks and builds your documentation as two campaigns, and `runs-remote
docs-publish` then plans a publish of the built folder to an SSH host. The plan
needs a passing summary from each stage for the same source tree, and the
publish needs an approval from a person at a terminal.

OxidePM is Linux only. This page uses the `runs` and `runs-remote` adapters
(see the [Runs README](../../runs/README.md) and the
[runs-remote README](../../runs-remote/README.md)) with OxidePM 0.5.0-rc.3 or
later for the approval inbox. Import and enable both first with
`oxidepm adapter import` and `oxidepm adapter enable`. Run every command in
your project directory, a Git repository with a tracked `docs/index.html` that
contains the text `Documentation home`.

Sample output on this page comes from a run of the container suite. Run IDs,
hashes and approval IDs differ on every run, and project paths are shown as
`/work/NAME`.

## Set up the project

This page uses a throwaway repository with one page. Use your own checkout
instead.

```sh
# example: docs-publish
mkdir docs
echo "<h1>Documentation home</h1>" > docs/index.html
git init --quiet --initial-branch=main
git add docs
git commit --quiet -m "Add the documentation home page"
```

## Lint and build with campaigns

Each stage is a campaign with one row. Set `tree` to the label of the tree you
check and build, here the tree ID of HEAD. A row passes only when its log has the
pass line.

```sh
# example: docs-publish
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
```

```sh
# example: docs-publish
# expect: exit 0, verdict PASS
oxidepm runs-campaign start docs-lint.toml
```

```text
PASS
campaign docs-lint passed
lint passed 1s - (pgid 5757)
Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`.
spent 1s and 0 units
summary runs/summaries/r1a249c6f34e-16790001.json
sha256 bbd38d9d31f140289123e62aaf5aed72ceffdff5ba5b6117216517b1e584107d
{"kind":"gate","ref":"runs/summaries/r1a249c6f34e-16790001.json","checksum":"bbd38d9d31f140289123e62aaf5aed72ceffdff5ba5b6117216517b1e584107d"}
```

```sh
# example: docs-publish
# expect: exit 0, verdict PASS
oxidepm runs-campaign start docs-build.toml
```

```text
PASS
campaign docs-build passed
build passed 1s - (pgid 5797)
Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`.
spent 1s and 0 units
summary runs/summaries/r1a249c6f390-16a10001.json
sha256 0ebfb20c1a844fbd04c6c10fac786bdbdbc161ffd4446f8217eb64913898e945
{"kind":"gate","ref":"runs/summaries/r1a249c6f390-16a10001.json","checksum":"0ebfb20c1a844fbd04c6c10fac786bdbdbc161ffd4446f8217eb64913898e945"}
```

Copy the two summaries that Runs wrote into the project, so that the
publishing adapter can read them under its own grant. The printed `summary` path
is relative to the Runs state directory.

```sh
# example: docs-publish
state="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/runs"
cp "$state/$(oxidepm --json runs-campaign report docs-lint | jq -r .result.summary)" lint-summary.json
cp "$state/$(oxidepm --json runs-campaign report docs-build | jq -r .result.summary)" build-summary.json
```

## Plan the publish

Use an SSH alias from your own SSH configuration. `site_dir` is a folder in the
project with regular files only: symbolic links are refused. `remote_dir` is an
absolute path strictly below `remote_base`, and its parent must already exist.
Each `[[live]]` check makes a direct request with redirects off and looks for
the text in the first MiB of the body. The checks start after up to five
seconds and retry every five seconds within `live_wait_secs`.

```toml
# example: docs-publish
# file: publish.toml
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

Without a flag, `docs-publish` prints a plan and contacts nobody: the site
digest, the exact SSH, rsync and curl commands, and the live checks. It
refuses to plan unless both summaries are version 1 summaries with the verdict
`PASS` and the same non-empty tree label. The command lines are long, so this
example cuts each line to 100 characters.

```sh
# example: docs-publish
# expect: exit 0, text Plan digest
oxidepm runs-remote docs-publish publish.toml | cut -c1-100
```

```text
Publish docs to docs-host:/srv/www/documentation
Source tree: "8c394fce6144c578981f23be2b7f5425cce67999"
Site: {"bytes":28,"digest":"5c57d57a7e4c0f3cfb65f26d906d206d359ee899a886095abfcb3119634ea063","files
preflight: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","
transfer: {"args":["-a","--delete","--no-owner","--no-group","--checksum","--protect-args","-e","ssh
clear_previous: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=y
keep_previous: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=ye
activate: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-
Live wait (seconds): 10
{"curl":{"args":["--disable","--globoff","--fail-with-body","--silent","--show-error","--max-time","
On a failed live check the previous folder is swapped back once when one was present.
quarantine: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes",
restore: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a
Plan digest: ef43c5bf3b943b148cc204e62da971e64ab586f75647c318ef5d175ede2b6a12
```

Ask for an approval. It covers the destination, the tree label, the file list
and contents, the commands and the live checks. The request also stays offline.

```sh
# example: docs-publish
# expect: exit 0, text Approval ID
oxidepm runs-remote docs-publish publish.toml --request | cut -c1-100
```

```text
Publish docs to docs-host:/srv/www/documentation
Source tree: "8c394fce6144c578981f23be2b7f5425cce67999"
Site: {"bytes":28,"digest":"5c57d57a7e4c0f3cfb65f26d906d206d359ee899a886095abfcb3119634ea063","files
preflight: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","
transfer: {"args":["-a","--delete","--no-owner","--no-group","--checksum","--protect-args","-e","ssh
clear_previous: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=y
keep_previous: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=ye
activate: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-
Live wait (seconds): 10
{"curl":{"args":["--disable","--globoff","--fail-with-body","--silent","--show-error","--max-time","
On a failed live check the previous folder is swapped back once when one was present.
quarantine: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes",
restore: {"args":["-o","BatchMode=yes","-o","ConnectTimeout=10","-o","StrictHostKeyChecking=yes","-a
Plan digest: ef43c5bf3b943b148cc204e62da971e64ab586f75647c318ef5d175ede2b6a12
Approval ID: apr_51fe52b90e156dbab2f75c29ce856eb2
oxidepm approvals approve apr_51fe52b90e156dbab2f75c29ce856eb2
oxidepm runs-remote docs-publish 'publish.toml' --approval apr_51fe52b90e156dbab2f75c29ce856eb2
```

## Approve and apply

Approving and applying need a real SSH host and a live site, so the suite does
not run them. Approve in a terminal, then apply with the same spec. A change to
the folder or the spec needs a new request.

```sh
# not run: needs an SSH host that accepts the publish and a live site
oxidepm approvals approve APPROVAL_ID
oxidepm runs-remote docs-publish publish.toml --approval APPROVAL_ID
```

The apply call transfers into `remote_dir.next` with rsync, moves the current
site to `remote_dir.prev`, moves `remote_dir.next` into place and runs the live
checks. If a live check fails, it moves the failed site to `remote_dir.bad` and
restores `remote_dir.prev` once when one exists. The run then records `FAIL`
with `rolled_back`. Move a retained `remote_dir.bad` aside before you try
another publish. If a remote command is interrupted, inspect the destination
folders before you retry.

## What is proven

- Lint and build as campaigns, the summaries, the offline plan and the
  approval request: `container-tested` on x86_64 by the examples on this page.
- Apply, with the transfer, the swap, the live checks and the rollback:
  `integration-tested` against a fake host and a local web server. It is not
  container-tested and has not been run against a live site or a real host.
  `owner-seen` (real docs-publish host) still to do.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Gate a release](gate-a-release.md) for a release check and
[Deploy to runs-remote](deploy-to-runs-remote.md) for deploying a checkout.
