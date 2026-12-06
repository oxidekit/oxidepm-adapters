# Secret policy

This optional adapter lets a person inspect policy and manage approvals for named
secret references.
A process running as your Linux user can read files this adapter can read,
change the policy, and use the daemon's human socket. Use a separate OS identity
to isolate an untrusted process from those files and the human socket.

The service starts disabled after local import. Enabling it requires a
person's consent. Its manifest allows opted-in, read-only host access and
filesystem reads and writes under the adapter's own state directory. It
requires filesystem, network and spawn enforcement. Network access and
spawning are disabled. The manifest grants no events, passed variables or
pathname sockets.

Place an owner-owned regular `policy.toml` with mode `0600` directly in the
adapter state directory. The policy limit is 64 KiB. For example:

```toml
[secret."Build.Token"]
backend = "envfile"
key = "/path/to/adapter/state/build.env#TOKEN"
purpose = "Read build metadata"
apps = ["build-job", "@build"]
ttl_secs = 600
max_uses = 1
min_length = 8
```

Reference names use 1–64 ASCII letters, digits, dots, underscores or
hyphens. App names, tags and purposes match exactly, including case. The
optional `exec` is an exact argv array starting with an absolute executable.
The TTL range is 1–3,600 seconds. The permitted use range is 1–1,000. Value
length is measured in UTF-8 bytes with a minimum setting of six.

Use `oxidepm secrets status` for the policy digest, entry count and approvals,
`oxidepm secrets list` for selector and purpose metadata, or
`oxidepm secrets policy check` to validate the file. The commands also
work as dry runs. They inspect policy metadata only.

## Request and use

1. `oxidepm secrets request NAME --purpose TEXT (--app APP | --run) [--ttl SECS] [--count N]` checks the exact policy purpose and recipient, then creates a request bound to the current policy and, for `--run`, the configured argv.
2. `oxidepm approvals show ID` displays the pending request, its binding digest and expiry.
3. `oxidepm approvals approve ID` records confirmation from a terminal on the same account. This is a deliberate second step by that account.
4. `oxidepm secrets use ID` checks the current binding, claims the approval once and records the use. This command performs approval accounting only.

An app request binds the registered app ID when available. A request by name
before registration requires an explicit name rule. A registered app's tags
and identity are checked again at use. A run request binds the exact policy
argv without including it in the approval subject or in status.

The requested TTL is capped by policy and subject to the daemon's inbox limit.
The count defaults to one and cannot exceed the policy's `max_uses`. Each
requested use creates a separate approval ID and requires its own confirmation.
The inbox applies its pending and rate limits to each ID. Approvals expire and
each can be claimed once.

`oxidepm secrets status` lists pending and approved requests with their expiry.
Pending requests survive a restart. A policy edit invalidates older bindings.
`oxidepm secrets cancel ID` revokes a request in the adapter and cancels it in
the inbox while it is pending. An inbox row already approved remains visible
there until expiry, with its local grant revoked. Private `uses.json` holds
active grants and the most recent 1,024 detailed audit notes. The daemon audit
records the approval transitions and generic adapter notes.

## State-local envfiles

The read-only library backend accepts an absolute `path#KEY` pointer to
one file directly in the verified state directory. Use an owner-owned
regular UTF-8 file with mode `0600` and at most 64 KiB. The selected key
must occur once. Its value must be nonempty, NUL-free and meet the
configured byte minimum. Quoted values support escaped newlines.

The backend returns an opaque, non-serializable buffer for future private
delivery. Owned read and parsed value buffers are cleared when released.
Parser intermediates, swap and copies held by other processes are outside
that guarantee.

The default OxidePM backup excludes adapter state, including these source
files. A whole-home backup may include them. The daemon's app `env_file`
setting is a separate configuration feature that can save environment
values in daemon state.
