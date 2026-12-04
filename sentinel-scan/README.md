# Sentinel Scan

Sentinel Scan records Git remote additions, URL changes, removals and pushes,
and checks commit diffs and canary files in configured repositories. It uses the Sentinel item store, alert spool, feed and
inboxes in its own adapter state directory.

## Enable and configure

Import the local adapter archive with its SHA-256 and inspect the grant before
accepting the displayed fingerprint.

    oxidepm adapter import /path/to/sentinel-scan.tar.gz --sha256 SHA256
    oxidepm adapter info sentinel-scan

Write a config.toml in the sentinel-scan adapter state directory under
$OXIDEPM_HOME/adapters/state, then enable the adapter.

    oxidepm adapter enable sentinel-scan --accept FINGERPRINT
    oxidepm sentinel-scan status

The config accepts up to 64 repositories. Use an absolute path for each
repository. Labels can contain up to 48 ASCII letters, digits, dots, underscores
and hyphens. The default label comes from the directory name. The service scans
at startup, every 300 seconds by default, and on request. Status shows the last
completed scan and whether a scan is in progress. A scan-now request made
during a scan waits for that pass to complete. If a configured repository path
is missing at startup, Sentinel Scan retries it on later passes and establishes
a baseline when the repository becomes available.

    poll_interval_secs = 300

    [[repos]]
    path = "/home/operator/projects/example"
    label = "example"

The first successful scan establishes the remote baseline and reflog positions.
Later scans compare remotes with the baseline. Restoring the original remote
configuration clears the corresponding items. A new tracking reflog entry whose
message starts with update by push raises an item. Resolve it after checking
the push.

If the saved reflog record falls outside the bounded tail or has been replaced,
scan-now and status report a push history gap. The scanner resumes from the
most recent complete record after saving the new position. The gap stays
visible on later passes while the tail has no complete record.

    oxidepm sentinel-scan scan-now
    oxidepm sentinel-scan items
    oxidepm sentinel-scan sent
    oxidepm sentinel-scan resolve ITEM_ID
    oxidepm sentinel-scan wrong ITEM_ID
    oxidepm sentinel-scan stats

## Files and permissions

The manifest requests the broad fs.read = any grant. The sandbox allows reads
of the host filesystem outside OXIDEPM_HOME, with access to Sentinel Scan's own
state directory inside it. The adapter uses code-level confinement to limit
repository reads to the configured roots. Accepting the grant means trusting
this code to enforce that smaller boundary. The adapter writes its state below
its own state directory and has no network, process-spawn, lifecycle, admission
or app log grant.

The scanner reads Git config, packed-refs, tracking refs under refs/remotes,
reflogs under logs/refs/remotes, and logs/HEAD. It uses descriptor-relative opens
with symlinks blocked inside the roots. A Git directory pointer must resolve
within a configured root. For a standard linked worktree, the shared config and
tracking metadata must also lie within that root. A repo with inaccessible or
invalid metadata appears as scan_refused in status. The scanner reads config
files up to 1 MiB and up to 256 KiB from the tail of each reflog.

Items, alerts, the feed and the inboxes carry repository labels, sanitized remote
names, counts and evidence identifiers. They omit URLs, raw paths, credentials
and reflog messages. The private repos.json baseline stores a SHA-256 digest of
each full URL and a host/path form with user information, query strings and
fragments removed. The daemon status reports public-flip check: not checked
(no network access).

## What the diff scan reads and never prints

The scanner reads objects reachable from HEAD and the local remote-tracking
refs. It handles loose and packed objects through the same confined reader as
the repository metadata checks. It uses the objects in the configured Git
directory and ignores alternate object directories, configuration includes,
external diff and filter settings. The adapter has no process-spawn grant.

Each commit is compared with its first parent. A root commit is compared with
an empty tree. The scanner tests only added lines of changed text blobs. A file
at a new path is treated as an addition. Files with a NUL byte in the first
8 KiB or over the blob size limit are skipped and counted. When a comparison
needs a previous blob that is binary or oversized, the comparison is skipped
too.

A finding includes the repository label, rule, hit count, and evidence IDs
with an abbreviated commit ID and a line number. The item detail shows a
sanitized path of up to 120 characters and a line number. Paths that match a
secret shape, marker, or canary pattern are redacted. Findings, state outputs
and diagnostics omit the matched text and source lines. Private-key headers
and registered canaries trigger Critical findings. Other secret shapes,
markers and unregistered canary shapes trigger Warning findings.

## Markers

Use literal markers for names or phrases you want flagged in your own
repositories. Matching is case-sensitive by default.

    [leak]
    markers = ["example-internal-name"]
    marker_case_insensitive = true

Configure up to 64 markers with 1 to 128 characters each.

## Canary files and their limits

Create a synthetic token with `oxidepm sentinel-scan canary new NAME`. The
command displays the value once. The registry stores its hash. List registrations
with `oxidepm sentinel-scan canary list` and remove one with
`oxidepm sentinel-scan canary remove NAME`. Sentinel Scan and Sentinel keep
their registries in their respective state directories.

To watch a canary file, create it with the token and configure its absolute
path and registry name.

    [[canary_files]]
    path = "/home/operator/projects/example/inspection-canary"
    canary = "inspection"

The scanner records a metadata baseline on first sight and checks the file
with stat calls only. A missing file, a change in inode, size, modification
time or change time, or an access time newer than both the baseline and the
current modification time raises a Critical item.

Most Linux mounts use relatime. The kernel updates access times lazily, so a
read can go unnoticed. On a noatime mount, reads leave access times unchanged.
The commit and log checks are the reliable signals when a token appears there.
Use Sentinel's canary commands for tokens intended for app logs.

## Time and size caps

The defaults below apply per repository and pass.

    [leak]
    max_commits_per_pass = 500
    max_blob_bytes = 262144
    deadline_ms = 20000
    max_bytes_per_pass = 67108864

The commit limit can be raised to 5,000. The blob limit can be raised to 1 MiB
and the byte budget to 96 MiB. The byte budget covers decoded object data and
the packed files loaded through the confined reader. A pack must fit in the
remaining budget for the scanner to read its objects. Time is checked between
reads and while walking changes.

A truncated window raises a Warning and shows the number of known remaining
commits. More commits may remain beyond the recorded frontier. The scanner
checkpoints completed commits in `scanned.json` and resumes unfinished work
later. The watermark retains tip boundaries and up to 20,000 completed commit
IDs per repository. Failed reads appear as `not checked` with a fixed reason.
