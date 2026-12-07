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

The manifest grants named execution of Git and outbound network access for
read-only CI status polling (`api.github.com` by default). Add each configured
repository's absolute path to the manifest's `permissions.fs.read` before
importing it, then consent to the updated grant. The daemon requires
filesystem and spawn enforcement. Outbound destination hosts are checked by
the adapter and are not enforced per host by the Linux kernel sandbox; the
adapter enforces `allowed_hosts` and refuses redirects and proxies itself.
Use a canonical path to a checkout with its own `.git` directory or to a
bare repository. Keep repository directories outside the adapter's state
directory to retain a read-only filesystem grant.

The adapter searches `/usr/bin/git` first, then `/usr/local/bin/git`.
The daemon resolves named grants in the opposite order. If Git is installed
in both locations, the two paths must identify the same executable for
the named grant to work. The adapter uses a cleared environment and fixed
options. It refuses config includes, external diff commands, process filters,
filesystem monitors, custom SSH commands and pagers, alternate reference
commands, promisor remotes, alternate object stores and unsupported Git
extensions. Each Git command has a 20-second deadline and a combined
4 MiB output limit.

## Hand-off between machines

Choose an existing hand-off directory. A directory under adapter state uses
the existing write grant. For a directory elsewhere, add its canonical
absolute path to `permissions.fs.write` and consent to the updated grant.
Keep the hand-off directory outside your repositories. It must be writable
only by its owner. Bundle and digest names can be relative to this directory
or absolute within it.

Add the receiving policy to the existing `[[repo]]` entry, then add the
shared hand-off table at the end of the file:

```toml
author_allow = ["dev@example.org"]
date_min = "2026-01-01T00:00:00Z"
date_max = "2026-12-31T23:59:59Z"
max_bundle_bytes = 52428800
bundle_gates = "fail"

[handoff]
dir = "/srv/git-handoff"
```

1. On the sending machine, run
   `oxidepm repo bundle create example --range origin/main..main --out change.bundle`.
   The range must include commits and end at a branch or tag. Creation
   reports the file size, advertised ref and object ID, and commit count.
2. Copy `change.bundle` and `change.bundle.sha256` to the receiving machine's
   hand-off directory.
3. On the receiving machine, run
   `oxidepm repo bundle verify example change.bundle`. A failed verdict exits
   1 and includes a code identifying the first failed check. A verified
   verdict exits 0.
4. Fetch remote-tracking refs before using the bundle to prepare a push.
   The person handling the bundle decides which changes to push.

Verification checks the SHA-256 sidecar and the receiving repository's
prerequisite commits. It then imports the advertised branches and tags into
a disposable bare repository under adapter state. It checks the author and
committer of every introduced commit against exact names or email addresses
in `author_allow`. The allowlist starts empty. Optional date bounds are
inclusive. The frozen-path check covers changes introduced by those commits.
The size check runs on each advertised tip. Set `bundle_gates = "warn"` to
report frozen-path and line-count failures as warnings. The bundle byte
limit always applies and defaults to 50 MiB. Git also runs under the daemon's
file-size and memory limits.

Each request sends an audit note to the daemon. Detailed receipts with the
repository name, file name, result code and counts live in `bundle-audit/`
under the adapter's state directory. Verification leaves the receiving
repository untouched. A matching hash checks the copied bytes. The
author and committer fields are self-reported, and verification provides
no content review.

## CI watcher

Add a `[repo.ci]` table inside an existing `[[repo]]` entry in `repo.toml`:

```toml
[[repo]]
name = "example"
path = "/srv/git/example"

[repo.ci]
provider = "github"
base_url = "https://api.github.com"
allowed_hosts = ["api.github.com"]
repository = "owner/name"
token_file = "tokens/ci.token"
timeout_secs = 15
max_failure_lines = 40
max_line_bytes = 240
max_response_bytes = 524288
```

- `oxidepm repo ci example --branch main --json` polls the latest workflow run
  for `main` (or pass `--run ID` for a specific run ID) and returns only
  failing step names and matching failing test or error lines.
- Pass `--dry-run` to validate configuration, branch name, host allow-list,
  and `token_file` permissions without opening a network connection.
- The command is human-only; non-human actors are refused before any file or
  network access.
- Exit code `0` reports a valid CI verdict, including a failing CI run.
  Exit code `2` reports a configuration, token, policy, or network refusal.

### Token and sandbox boundaries

- Store a read-only token in a `0600` regular file inside the adapter's state
  directory (`$STATE`) and reference it by a relative path in `token_file`.
  Absolute paths, parent traversal (`..`), symlinks, non-regular files, files
  above 4 KiB, and group- or world-accessible permissions are refused. The
  token is never accepted from command-line arguments or environment variables
  and is never written to stdout, stderr, JSON output, or audit logs.
- Before polling runs or logs, the adapter probes the repository endpoint and
  refuses write-scoped tokens (`WRITE_TOKEN_REFUSED`) when scope headers or
  repository permission flags report write, maintain, or admin access.
- Outbound network is granted to the adapter for configured hosts. Because the
  Linux sandbox allows outbound network and cannot enforce destination hosts
  per host in the kernel, the adapter itself validates every request host
  against `allowed_hosts`, disables HTTP proxies, and refuses all HTTP
  redirects. Plain `http://` is rejected except for explicit loopback
  `127.0.0.1:<port>` or `[::1]:<port>` endpoints listed in `allowed_hosts`
  for local testing.
- Remote CI text is stripped of ANSI escape sequences and control characters,
  truncated to `max_line_bytes` per line and `max_failure_lines` lines (with
  `truncated: true` when capped), and marked with
  `"untrusted_remote_text": true` and `"alert_echo": false`. Treat all remote
  CI output as untrusted text and never echo it into alerts. Each invocation
  records an adapter-authored daemon audit note containing only local metadata
  and the closed-set conclusion or refusal code.

## Reference

See the [Repo reference](../docs/recipes/repo.md) and the
[Run agents without giving them your keys or your sudo password](../docs/recipes/agents-without-keys.md)
walkthrough for a short command summary and worked example.
