# Gate a release

Runs can record your tests against an exact commit, check that a fresh clone
builds and passes its smoke test, run a proof that checks log markers, and then
read all of that evidence in one release preflight that answers READY or NOT
READY. Preflight only reports: it never tags, pushes, signs or uploads.

OxidePM is Linux only. This page uses the `runs` adapter (see the
[Runs README](../../runs/README.md)) and the smoke matrix library (see the
[runs-matrix README](../../runs-matrix/README.md)) with OxidePM 0.5.0 or later.
Import and enable the adapter first with `oxidepm adapter import` and
`oxidepm adapter enable runs`. The gate reads local files and has no network
access.

Sample output on this page comes from a run of the container suite. Run IDs,
commit and tree hashes and timings differ on every run, and project paths are
shown as `/work/NAME`.

## Set up a work directory and a repository

The commands run in a work directory that holds the repository, the evidence
and the specs. Keep the evidence and the artifacts outside the repository, or in
ignored paths, so the checkout stays clean. This page uses a throwaway
repository. Use your own checkout instead.

```sh
# example: release-gate
mkdir -p repo artifacts
cat > repo/VERSION <<'EOF'
version = "1.2.3"
EOF
printf '# Releases\n## 1.2.3\n' > repo/CHANGELOG
cat > repo/smoke.sh <<'EOF'
#!/bin/sh
echo "SMOKE OK"
EOF
chmod +x repo/smoke.sh
git -C repo init --quiet --initial-branch=main
git -C repo add VERSION CHANGELOG smoke.sh
git -C repo commit --quiet -m "Release 1.2.3"
git -C repo tag v1.2.2
echo "Project notes" > repo/notes.txt
git -C repo add notes.txt
git -C repo commit --quiet -m "Add project notes"
echo "release payload" > artifacts/app.txt
```

## Record the tests against the commit

Give `runs-exec` the full commit and tree IDs of what you test, so the evidence
names them. A test passes only when its log has the pass line. A program that
exits 0 without printing it fails. This stand-in prints `OK`. Use your own test
command.

```sh
# example: release-gate
# expect: exit 0, text passed
state="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/runs"
oxidepm --json runs-exec release-tests \
  --source "$(git -C repo rev-parse HEAD)" --tree "$(git -C repo rev-parse 'HEAD^{tree}')" \
  --pass-line '^OK$' -- echo OK > tests-run.json
jq '.result | {state, source_id, tree_hash, summary: .detail.summary}' tests-run.json
cp "$state/$(jq -r .result.detail.summary tests-run.json)" tests.json
```

```text
{
  "state": "passed",
  "source_id": "8e2b50fea79bcef31fcce8666fda0b56b01c87fc",
  "tree_hash": "d7f64f7ce484ac98fdc9a45eb0731bf0b2337228",
  "summary": "runs/summaries/r1a249c6ed6e-15200000.json"
}
```

The last line copies the Runs summary into the work directory, because
preflight reads it under its own grant.

## Check a fresh clone

The fresh-clone gate clones the local repository into a private directory with
hooks disabled, removes the clone's origin, runs the steps and passes only if
the clone is still clean and still matches the source commit and tree.

```toml
# example: release-gate
# file: fresh.toml
name = "release-fresh"
source = "repo"

[[steps]]
id = "smoke"
argv = ["./smoke.sh"]
timeout_secs = 10
pass_line = "^SMOKE OK$"
```

```sh
# example: release-gate
# expect: exit 0, text dry run
oxidepm --dry-run runs-fresh clone fresh.toml
```

```text
dry run: would clone release-fresh and run 1 smoke steps
```

```sh
# example: release-gate
# expect: exit 0, verdict PASS
state="${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/runs"
oxidepm --json runs-fresh clone fresh.toml > fresh-run.json
jq '.result | {verdict, summary}' fresh-run.json
cp "$state/$(jq -r .result.summary fresh-run.json)" fresh.json
```

```text
{
  "verdict": "PASS",
  "summary": "runs/summaries/r1a249c6edca-15700000.json"
}
```

Add `scan_list = "release-patterns.txt"` to the spec to also scan the clone for
patterns that must not ship. The gate takes the source from a local working
tree. To check a remote revision, clone or update it first, outside Runs.

## Run a proof

A proof run starts commands and checks their logs against markers that must
appear, must not appear, must appear a number of times or must appear in order.
Each row can run once for every input profile you list. The run records the
proof level `bot-proven`. It never promotes itself to `player-seen`.

```toml
# example: release-proof
# file: proof.toml
name = "input-smoke"
source = "sample-build"
tree = "sample-tree"

[[rows]]
id = "input"
argv = ["sh", "-c", 'printf "%s\n" READY "glyph=$1" FRAME FRAME', "fixture"]
timeout_secs = 10
profile = ["keyboard", "controller"]

[[profile]]
name = "keyboard"
env = { DEVICE = "keyboard" }
extra_argv = ["keys"]

[[profile]]
name = "controller"
env = { DEVICE = "controller" }
extra_argv = ["pad"]

[[expect]]
id = "ready"
kind = "must"
text = "READY"

[[expect]]
id = "no_fatal"
kind = "must_not"
pattern = "^FATAL"

[[expect]]
id = "frames"
kind = "count"
text = "FRAME"
count = 2

[[expect]]
id = "keys_glyph"
kind = "must"
text = "glyph=keys"
profile = "keyboard"

[[expect]]
id = "pad_glyph"
kind = "order"
pattern = "^glyph=pad$"
after = "ready"
rows = ["input"]
profile = "controller"
```

```sh
# example: release-proof
# expect: exit 0, verdict PASS
oxidepm runs-proof run proof.toml
```

```text
proof r1a249c6eef1-15a60000 PASS (bot-proven)
{"kind":"gate","ref":"runs/summaries/r1a249c6eef1-15a60000.json","checksum":"6fb5fc5669bf45af040b86b4c1776e5af8bf19b164c8a0e186f05dd547129710"}
```

Only a person can record that they saw the proof, through the approval inbox.

```sh
# not run: needs a person at a terminal to approve; the suite never records a human acknowledgement
oxidepm runs-proof ack RUN_ID --note "Checked input on both controllers"
oxidepm approvals approve APPROVAL_ID
oxidepm runs-proof ack RUN_ID --approval APPROVAL_ID
```

## Run the smoke matrix

The smoke matrix plans and judges a grid of container cells (install, start,
health check, update, uninstall) against a backend you supply. It is a Rust
library, and a real engine backend and adapter integration are separate work.
The tests drive it with a fake backend.

```sh
# not run: the matrix has no command; the container suite runs the compiled test harnesses with the fake backend
cargo test -p oxidepm-adapter-runs-matrix --locked --offline
```

## Run the release preflight

Preflight checks a clean worktree and index, the branch, the version (the
pattern must capture exactly one value at HEAD), the changelog entry for that
version, the test summaries, the fresh-clone summary, a scan for patterns that
must not ship, and the artifact sizes and checksums. The summaries must name the
commit and tree of HEAD. The scan list holds one regular expression per line.
With `since_tag` it also scans the lines added since that tag. Start from
[the sample spec](../../runs/examples/release-sample.toml).

```sh
# example: release-gate
printf '%s\n' '^NEVER_SHIP$' > patterns.txt
```

```toml
# example: release-gate
# file: release.toml
name = "release-1-2-3"
repo = "repo"
expected_branch = "main"

[version]
file = "VERSION"
pattern = '^version = "([^"]+)"$'

[changelog]
file = "CHANGELOG"
must_contain = "## {version}"

[tests]
summaries = ["tests.json"]

[fresh]
summary = "fresh.json"

[scan]
patterns_file = "patterns.txt"
since_tag = "v1.2.2"

[artifacts]
dir = "artifacts"
max_artifact_mb = 500
```

```sh
# example: release-gate
# expect: exit 0, text would check
oxidepm --dry-run runs-release preflight release.toml
```

```text
dry run: runs-release would check release-1-2-3 and save a private report
clean tree, branch, version, changelog, tests, fresh clone, scan, artifacts
This check only reports. It does not tag, push, sign or upload.
```

```sh
# example: release-gate
# expect: exit 0, verdict READY
oxidepm runs-release preflight release.toml
```

```text
release preflight r1a249c6f127-15f50000 READY
clean_tree PASS worktree and index are clean
branch PASS current branch matches
version PASS version pattern matched once
changelog PASS changelog names the version
tests PASS all test summaries passed for HEAD and its tree
fresh_clone PASS fresh clone passed for HEAD and its tree
scan PASS the scan found no matches in eligible text
artifacts PASS artifact sizes and checksums recorded
tree coverage: 4 of 4 paths scanned, 0 binary, 0 oversized, 0 non-regular, 0 submodules
diff coverage: 1 of 1 paths scanned, 0 binary, 0 oversized, 0 non-regular, 0 submodules
report runs/reports/r1a249c6f127-15f50000.json
{"kind":"gate","ref":"runs/summaries/r1a249c6f127-15f50000.json","checksum":"b9cb73c55aca2c1c417c11ceb84c92e585580fa8895e841853d7309cdc17214b"}
This check only reports. It does not tag, push, sign or upload.
```

A READY checklist exits 0 and NOT READY exits 1. The report is saved as
`runs/reports/RUN_ID.json` under the adapter's private state, next to a version
1 summary. Preflight never tags, pushes, signs or uploads: tagging, pushing,
signing and uploading stay with you.

### When a check fails

Add a pattern that matches a line in the repository and run it again. The scan
fails, and the output lists each hit as `file:line:pattern-number`, with `diff:` in
front when the line was added since the tag.

```sh
# example: release-gate
# expect: exit 1, verdict NOT READY
printf '%s\n' '^NEVER_SHIP$' '^Project notes$' > patterns.txt
oxidepm runs-release preflight release.toml
```

```text
release preflight r1a249c6f31b-16320000 NOT READY
clean_tree PASS worktree and index are clean
branch PASS current branch matches
version PASS version pattern matched once
changelog PASS changelog names the version
tests PASS all test summaries passed for HEAD and its tree
fresh_clone PASS fresh clone passed for HEAD and its tree
scan FAIL the scan found matching lines
artifacts PASS artifact sizes and checksums recorded
tree coverage: 4 of 4 paths scanned, 0 binary, 0 oversized, 0 non-regular, 0 submodules
diff coverage: 1 of 1 paths scanned, 0 binary, 0 oversized, 0 non-regular, 0 submodules
notes.txt:1:2
diff:notes.txt:1:2
report runs/reports/r1a249c6f31b-16320000.json
{"kind":"gate","ref":"runs/summaries/r1a249c6f31b-16320000.json","checksum":"01bf990e26c9a37696fb459e1dc05c6d962b56f4e5fcb7dfdafe7b5b09f0b3be"}
This check only reports. It does not tag, push, sign or upload.
```

A dirty worktree, an evidence error, a failed fresh clone, a marker hit or an
incomplete scan always blocks readiness. A mismatch in the branch, the version
or the changelog, a recorded test failure or an oversized artifact can be
documented as a known failure with a reason and an expiry date in a
`[[known_red]]` table. The report then shows it as `KNOWN-RED`.

## What is proven

- Test evidence by commit, fresh clone, proof run and release preflight:
  `container-tested` on x86_64 by the container suite and by the examples on
  this page, and `integration-tested` in the workspace tests.
- The smoke matrix library: `container-tested` on x86_64 with the fake backend
  only. A real container engine backend is not yet verified.
- Proof level of a proof run: `bot-proven`. A `player-seen` record needs a
  person and is not exercised by the suite.
- On a real release: not yet verified on a real release.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Find flaky tests](find-flaky-tests.md) for a test-evidence companion and
[Build and check an Unreal package](build-and-check-an-unreal-package.md) for
the package checks.
