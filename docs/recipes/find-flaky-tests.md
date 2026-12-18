# Find flaky tests

Runs-flaky runs one test command many times from your project directory,
groups the results by test name and labels each test as passing, flaky or
consistently failing. A named failure can be excused for a limited time, and
the excuse stops working on its expiry date.

OxidePM is Linux only. This page uses the `runs` adapter (see the
[Runs README](../../runs/README.md)) with OxidePM 0.5.0 or later. Import and
enable it first with `oxidepm adapter import` and `oxidepm adapter enable runs`.
Run every command in your project directory.

Sample output on this page comes from a run of the container suite. Timestamps
differ on every run.

## Give the command a stand-in test

The test command must print one result per line. The default `cargo` format
reads `test NAME ... ok`, `test NAME ... FAILED` and `test NAME ... ignored`.
The `tap` format reads `ok 1 - NAME` and `not ok 1 - NAME`. The `regex` format
takes a `--line-regex` with named groups `name` and `status`.

This stand-in prints one test named `sample` and fails it on the 2nd, 5th and
9th run of every ten. Replace it with your own test command, for example a
`cargo test` wrapper script in your project directory.

```sh
# example: flaky-scan
cat > run-timing-test <<'EOF'
#!/bin/sh
set -eu
n=0
if [ -f counter ]; then read -r n < counter; fi
n=$((n + 1))
echo "$n" > counter
case $(((n - 1) % 10 + 1)) in
    2|5|9) echo 'test sample ... FAILED'; exit 1 ;;
    *) echo 'test sample ... ok' ;;
esac
EOF
chmod +x run-timing-test
```

## Scan

The scan runs the command 20 times by default, with a 600-second timeout for
each run and a 3000-second budget in total. Change them with `--runs`,
`--timeout` and `--budget`. A preview shows the command and the limits first.

```sh
# example: flaky-scan
# expect: exit 0, text dry run
oxidepm --dry-run runs-flaky scan unit-timing --runs 20 -- ./run-timing-test
```

```text
dry run: would run the command up to 20 times for unit-timing
```

A scan fails, with exit code 1, when a test fails without an excuse, when the
command errors, or when the scan is incomplete.

```sh
# example: flaky-scan
# expect: exit 1, verdict flaky
oxidepm runs-flaky scan unit-timing --runs 20 -- ./run-timing-test
```

```text
scan unit-timing: completed 20 of 20 runs, 0 unparsed
sample flaky 70.0% failed on runs [2, 5, 9, 12, 15, 19]
```

Each noteworthy line shows the test name, its verdict, the pass rate and the
numbers of the runs that failed. `70.0%` is the share of runs that passed, so
14 of 20 passed here. The verdict is `flaky` because the test has both passes
and failures. A test that failed every run is `consistent`, or
`new-regression` if it passed every run of the previous complete scan. A run
that printed no parsable result is `unparsed` and fails the scan.

## Excuse a known failure for a while

Excuse a failure only with a reason and an expiry date, at most 90 days ahead
(UTC). An active entry changes the verdict to `excused`. Once the date passes,
the entry is shown in the scan and no longer excuses the failure.

```sh
# example: flaky-scan
# expect: exit 0, text saved known test
oxidepm runs-flaky known add unit-timing sample \
  --reason "Timing test is noisy on shared runners" \
  --expires "$(date -u -d '+30 days' +%F)"
```

```text
saved known test
```

```sh
# example: flaky-scan
# expect: exit 0, text Timing test is noisy
oxidepm runs-flaky known list unit-timing
```

```text
sample 2027-01-05 Timing test is noisy on shared runners
```

Scan again. The stand-in starts counting again, so the same runs fail.

```sh
# example: flaky-scan
# expect: exit 0, verdict excused
rm counter
oxidepm runs-flaky scan unit-timing --runs 20 -- ./run-timing-test
```

```text
scan unit-timing: completed 20 of 20 runs, 0 unparsed
sample excused 70.0% failed on runs [2, 5, 9, 12, 15, 19]
```

List the recent scans with `history`. Each line has the scan time in Unix
milliseconds, the runs completed out of the runs requested, and `pass`, `fail`
or `incomplete`. The excused scan is a `pass`. Remove an entry with
`oxidepm runs-flaky known remove unit-timing sample` when the test is fixed.

```sh
# example: flaky-scan
# expect: exit 0, text 20/20
oxidepm runs-flaky history unit-timing --last 5
```

```text
1796534102872 20/20 fail
1796534103351 20/20 pass
```

The complete latest result is `flaky/unit-timing/latest-scan.json` in the private
adapter state directory. History keeps 200 scans.

## What is proven

- Flaky scan, the pass rate, the verdicts and the failed run numbers:
  `container-tested` on x86_64 by the flaky scenario of the container suite,
  and `integration-tested` in the workspace tests.
- The excuse list (`known add`, `known list`) and the `excused` verdict: run
  by the examples on this page against the container suite's fixtures on
  x86_64, and `integration-tested` in the workspace tests.
- With a real project's test command: not yet verified with a real project's
  test command.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Gate a release](gate-a-release.md) for the checks that run before a
release.
