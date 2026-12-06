# Run a soak with caps and resume

Runs steps a list of checks, called a campaign, under a total time cap and a
money cap that you declare, and keeps an append-only record of every row. A
campaign can be spread over several calls, so an OxidePM cron app can step it
every hour, and an interrupted campaign resumes from the next unfinished row.

OxidePM is Linux only. This page uses the `runs` adapter (see the
[Runs README](../../runs/README.md)) with OxidePM 0.5.0 or later. Import and
enable it first with `oxidepm adapter import` and `oxidepm adapter enable runs`.
Run every command in your project directory. The scripts here are stand-ins:
`soak.sh` sleeps for the number of seconds you give it. Use your own harness and
a real duration.

Sample output on this page comes from a run of the container suite. Run IDs,
hashes, process IDs and timings differ on every run, and project paths are
shown as `/work/NAME`.

## Write the checks and the spec

Create two small scripts and a protected corpus directory. The campaign checks
the protected paths before and after each row and fails a row that removes or
changes a file there.

```sh
# example: soak-campaign
mkdir -p tools corpus
echo seed > corpus/seed.txt
cat > tools/smoke.sh <<'EOF'
#!/bin/sh
sleep 2
echo "SMOKE OK"
EOF
cat > tools/soak.sh <<'EOF'
#!/bin/sh
sleep "$2"
echo "SOAK OK"
EOF
chmod +x tools/smoke.sh tools/soak.sh
```

The spec lists the rows in order. Every row needs a `pass_line`: a program that
exits 0 without printing it does not pass. `total_wall_secs` caps the time of
all rows together, and the `[money]` table caps a number you declare. Runs only
counts those units (one when a row starts and one more for each `unit_secs`),
and never spends or contacts anything.

```toml
# example: soak-campaign
# file: soak.toml
name = "nightly"
total_wall_secs = 10800
protect = ["corpus/"]
areas = ["smoke", "soak"]

[money]
cap = 180
unit_cost = 1
unit_secs = 60

[[rows]]
id = "smoke"
area = "smoke"
argv = ["./tools/smoke.sh", "--quick"]
timeout_secs = 30
pass_line = "^SMOKE OK$"
forbid = ["^ERROR:"]

[[rows]]
id = "soak"
area = "soak"
argv = ["./tools/soak.sh", "--duration", "5"]
timeout_secs = 1000
pass_line = "^SOAK OK$"
```

Preview the plan first. A preview starts no program, takes no lock and writes no
record.

```sh
# example: soak-campaign
# expect: exit 0, text dry run
oxidepm --dry-run runs-campaign start soak.toml
```

```text
campaign nightly dry run, budget 3000 seconds
smoke (30s) "/work/soak-campaign/tools/smoke.sh"
soak (1000s) "/work/soak-campaign/tools/soak.sh"
```

## Start, pause and step

A call has a time budget. Runs starts a row only if the row's whole timeout
fits in the time left. Here the budget of 1000 seconds fits the 30-second smoke
row, but after that the 1000-second soak row no longer fits, so the call ends
with `paused`.

```sh
# example: soak-campaign
# expect: exit 0, verdict paused
oxidepm runs-campaign start soak.toml --budget 1000
```

```text
paused
campaign nightly paused
smoke passed 3s - (pgid 6413)
soak pending 0s -
Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`.
spent 3s and 1 units
```

Step the campaign from the same directory. A person can do it, or an OxidePM
cron app can. `step` uses the copy of the spec that `start` saved.

```sh
# example: soak-campaign
# expect: exit 0, verdict PASS
oxidepm runs-campaign step nightly --budget 1000
```

```text
PASS
campaign nightly passed
smoke passed 3s - (pgid 6413)
soak passed 6s - (pgid 6453)
Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`.
spent 9s and 2 units
summary runs/summaries/r1a249c5ebe0-19310001.json
sha256 0cb5fa92783a106d750020fd6d9b4fd7de5fdcbe3aae5c1759ee720245c2d8c1
{"kind":"gate","ref":"runs/summaries/r1a249c5ebe0-19310001.json","checksum":"0cb5fa92783a106d750020fd6d9b4fd7de5fdcbe3aae5c1759ee720245c2d8c1"}
```

`report` shows the verdict, each row's seconds and failure code, the units
spent, and the path and SHA-256 of the summary. Add `--json` for the full
structure.

```sh
# example: soak-campaign
# expect: exit 0, verdict PASS
oxidepm runs-campaign report nightly
```

```text
PASS
campaign nightly passed
smoke passed 3s - (pgid 6413)
soak passed 6s - (pgid 6453)
Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`.
spent 9s and 2 units
summary runs/summaries/r1a249c5ebe0-19310001.json
sha256 0cb5fa92783a106d750020fd6d9b4fd7de5fdcbe3aae5c1759ee720245c2d8c1
```

A campaign that covered only some of its declared areas, for example with
`--only smoke`, reports `PARTIAL PASS`, never `PASS`.

## Step it from a cron app

This config keeps the campaign moving at the top of every hour. A relative
`cwd` starts at the directory that holds the config file, so save it in the
project directory. Check it with `--dry-run` before you start it.

```toml
# example: soak-cron
# file: nightly-step.toml
[[apps]]
name = "nightly-step"
binary = "/usr/local/bin/oxidepm"
args = ["runs-campaign", "step", "nightly"]
cwd = "."
restart = "never"
restart_cron = "0 * * * *"
```

```sh
# example: soak-cron
# expect: exit 0, text would_create
oxidepm --dry-run start nightly-step.toml
```

```text
ℹ Dry run of 'start_batch': this is what would happen. Nothing was changed.
  would_create  nightly-step [step 0]  runtime cmd; program /usr/local/bin/oxidepm
  ! the build steps and the launch command are known only when the app starts; nothing was resolved or built
```

Start it with `oxidepm start nightly-step.toml`.

```sh
# not run: starting the cron app would step the campaign every hour; the suite only checks the config
oxidepm start nightly-step.toml
```

## Watch an app while the campaign runs

`runs-soak watch` samples one app's memory, disk growth and a local probe over a
slice of time and raises an alarm for a leak or slow creep, not only for a fixed
ceiling. The app opts in with an `[apps.adapters.runs]` table.

```toml
# example: soak-watch
# file: worker.toml
[[apps]]
name = "worker"
binary = "/usr/bin/sleep"
args = ["120"]
cwd = "."

[apps.adapters.runs]
```

```sh
# example: soak-watch
# expect: exit 0, text 3 samples
oxidepm start worker.toml
mkdir results
printf '#!/bin/sh\nexit 0\n' > local-check
chmod +x local-check
oxidepm runs-soak watch nightly-soak --app worker --disk-dir results \
  --slice 3 --interval 1 --max-rss-mib 512 -- ./local-check
```

```text
✓ Started worker (id: 7)

Started 1 apps
soak nightly-soak: 3 samples
```

A real slice defaults to 3000 seconds with a 30-second interval. Read the
samples and any alarms afterwards. `fds` is always null because descriptor
counts are unavailable to sandboxed adapters, and a reading that could not be
taken, like the first memory reading of a new app, is null too.

```sh
# example: soak-watch
# expect: exit 0, text no alarms
oxidepm runs-soak series nightly-soak --last 2
oxidepm runs-soak show nightly-soak
```

```text
{"seq":2,"t_ms":1796534043590,"rss_bytes":1441792,"fds":null,"disk_bytes":null,"probe_ms":20,"gone":false}
{"seq":3,"t_ms":1796534044590,"rss_bytes":1441792,"fds":null,"disk_bytes":null,"probe_ms":20,"gone":false}
no alarms
```

## Resume after an interruption

If the adapter dies during a row, the next `step` or `resume` records that run
as aborted and marks the row interrupted. `resume` also checks that the spec
file still has the same SHA-256 and the same working directory and commands.
It refuses an edited spec, and it refuses to continue until you pass
`--rerun-interrupted`, because every row must be safe to run again. Check for
surviving processes first.

```sh
# not run: needs a campaign whose adapter was killed mid-row; the campaign scenario of the container suite does this
oxidepm reap --all --list
oxidepm runs-campaign resume nightly --rerun-interrupted
```

For a different scope, use a new campaign name.

## What is proven

- Campaign (start, pause, step, report, caps, `PARTIAL PASS`, interruption,
  refusal of an edited spec and resume): `container-tested` on x86_64 by the
  campaign scenario of the container suite, and `integration-tested` in the
  workspace tests.
- Soak monitor: `container-tested` on x86_64.
- These examples: run against the container suite's fixtures on x86_64. The
  cron app config is only checked with `--dry-run`. Stepping from cron has
  fixture coverage but has not been run against a long soak. A long soak under
  cron is `owner-seen` still to do.
- aarch64: not proven. The container run stops at the sandbox launcher under
  the emulation that was tried.

See [Find flaky tests](find-flaky-tests.md) and
[Gate a release](gate-a-release.md) for other uses of campaigns.
