# Repository observations

This optional adapter library compares branch and tag refs supplied as a
protocol v0 smart-HTTP upload-pack advertisement. Input is limited to 4 MiB
and 5,000 refs. An annotated tag and its peeled ID form one ref. Findings
are sorted by ref name and describe an addition, deletion, or move.
Ancestry requires commit objects.

Use one observer per source and supply times from a monotonic clock. The
first observation waits for explicit acceptance. Repeated fresh observations
refresh the timestamp and keep the same observation ID. Failed or stale
observations leave the accepted snapshot intact.

The push guard checks for the exact required `pushInsteadOf` entries in a
supplied Git config snapshot. It supports simple sections, quoted subsections,
values and comments. Includes and unsupported syntax make the snapshot
unverified. Finding a line confirms its presence in the snapshot. An effective
push URL can also depend on other configuration.

The library takes byte and string inputs. Transport, scheduling and Git
configuration discovery are separate integrations.

## Gates that only report

Place `repo.toml` in the adapter's state directory:

```toml
[[repo]]
name = "example"
path = "/srv/git/example"
base = "origin/main"
frozen = ["LICENSE", "schema/**"]

ceilings = [
  { glob = "src/parser/**", max_lines = 1200 },
  { glob = "src/**", max_lines = 5000 },
]
total_max_lines = 8000
```

- `oxidepm repo frozen example --json` reports changed paths matching a
  frozen rule. The default range is `origin/main..HEAD` or the configured
  base through HEAD. Supply `--range A..B` to compare other endpoints.
- `oxidepm repo size example --json` counts lines in committed blobs at HEAD.
  Each text file contributes to the total and to the first matching ceiling.
  An unterminated final line counts. Binary blobs and blobs above 2 MiB are
  listed separately. A binary blob counts as zero. An oversized blob makes
  the verdict fail because its line count is unavailable.

Both commands exit 0 when they return a verdict, including a failed verdict,
and exit 2 when the check could not run. The verdict is for the caller to use.
Patterns match the whole repository-relative path. `*` and `?` stay within
one path component. `**` crosses directory boundaries and `**/` can match
zero directories. Git paths are read with NUL framing. A path that cannot be
represented as UTF-8 makes the check fail to evaluate.

The manifest grants named execution of Git and disables network access.
Add each configured repository's absolute path to the manifest's
`permissions.fs.read` before importing it, then consent to the updated
grant. The daemon requires filesystem, network and spawn enforcement.
Use a canonical path to a checkout with its own `.git` directory or to a
bare repository. Keep repository directories outside the adapter's state
directory to retain a read-only filesystem grant.

The adapter uses a system Git executable, a cleared environment and fixed
options. It refuses config includes, external diff commands, process filters,
filesystem monitors, custom SSH commands and pagers, alternate reference
commands, promisor remotes, alternate object stores and unsupported Git
extensions. Each Git command has a 20-second deadline and a combined
4 MiB output limit.
