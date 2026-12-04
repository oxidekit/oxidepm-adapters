# Secret policy

This optional adapter lets a person inspect policy for named secret references.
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

Use `oxidepm secrets status` for the policy digest and entry count,
`oxidepm secrets list` for selector and purpose metadata, or
`oxidepm secrets policy check` to validate the file. The commands also
work as dry runs. They inspect policy metadata only.
