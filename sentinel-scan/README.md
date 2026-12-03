# Sentinel Scan

Sentinel Scan records Git remote additions, URL changes, removals and pushes in
configured repositories. It uses the Sentinel item store, alert spool, feed and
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
at startup, every 300 seconds by default, and on request.

    poll_interval_secs = 300

    [[repos]]
    path = "/home/operator/projects/example"
    label = "example"

The first successful scan establishes the remote baseline and reflog positions.
Later scans compare remotes with the baseline. Restoring the original remote
configuration clears the corresponding items. A new tracking reflog entry whose
message starts with update by push raises an item. Resolve it after checking
the push.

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

For file canaries, a relatime mount may coalesce reads without advancing the file
access timestamp. On a noatime mount, a read leaves that timestamp unchanged.
