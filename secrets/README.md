# Secret policy

This adapter is policy, not a wall while agents run as the same user. It gives
you human-only approvals, an audit trail, secret values kept out of argv,
environment and logs, and confinement of each approved command. See
[docs/SECRETS.md](docs/SECRETS.md) for the same-user demonstration and what
real separation would require.

## What the manifest allows

The adapter may start ANY program in the system directories (`/usr`,
`/lib`). The program is the one exact command that your private policy names
for a run request, so the manifest cannot list it in advance. That program
receives the secret on its standard input.

Everything else is narrow. The adapter has no network, reads only system
directories and its own state directory, and writes only that state
directory. Programs elsewhere cannot be read and so cannot be started. The
host access is opted-in and read-only. The manifest grants no events, passed
variables or pathname sockets. The adapter requires filesystem and network
enforcement. Spawning cannot be reported as enforced, because any program may
be started.

The command it starts is confined further, separately from the adapter (see
[Approved commands](#approved-commands)): it cannot read or change the policy,
any secret's source file or the adapter's records, cannot open a socket of any
kind, and writes only an empty working directory of its own. It can start
copies of its own program, and the time limit ends them.

The service starts disabled after local import. Enabling it requires a
person's consent, and the consent prompt marks the program grant as broad.

## Overview

This optional adapter lets a person inspect policy, manage approvals for named
secret references and run approved commands with a secret.
A process running as your Linux user can read files this adapter can read,
change the policy, and use the daemon's human socket. Use a separate OS identity
to isolate an untrusted process from those files and the human socket.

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
length is measured in UTF-8 bytes with a minimum setting of six. Entries may
also list up to 16 `dependants` (1–120 characters each, shown as a rotation
checklist) and an optional `rotate_length` (default 32, at least `min_length`
and at most 128).

Use `oxidepm secrets status` for the policy digest, entry count and approvals,
`oxidepm secrets list` for selector and purpose metadata, or
`oxidepm secrets policy check` to validate the file. The commands also
work as dry runs. They inspect policy metadata only.

## Request and use

1. `oxidepm secrets request NAME --purpose TEXT (--app APP | --run) [--ttl SECS] [--count N]` checks the exact policy purpose and recipient, then creates a request bound to the current policy and, for `--run`, the configured argv.
2. `oxidepm approvals show ID` displays the pending request, its binding digest and expiry.
3. `oxidepm approvals approve ID` records confirmation from a terminal on the same account. This is a deliberate second step by that account.
4. `oxidepm secrets use ID` checks the current binding, claims the approval once and records the use. For a run request it then starts the approved command, as described below. For an app request, starting or restarting the configured app resolves the secret at launch (see [Spawn-time secret injection](#spawn-time-secret-injection)); `oxidepm secrets use ID` performs approval accounting only.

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

## Approved commands

A run request is for the `exec` command of its policy entry. Write the
program as an absolute path that is already resolved: no symbolic link
anywhere in it, so `/usr/bin/bash` rather than `/bin/sh` on most systems.
The policy is refused when the program is inside the adapter state
directory or a `.password-store` directory, or when the program or a
directory above it is owned by a user other than root and you, or is
writable by group or others. The program must be a compiled (ELF)
executable in the system directories. A script is refused when it is used,
because the command may not execute its interpreter. Arguments are fixed in
the policy and passed as they are, without a shell, so shell syntax in them
has no effect. A command cannot take arguments at use time.

`oxidepm secrets use ID` then does the following, in order:

1. It checks the approval, the policy binding and the program, reads the
   value, and sets up the confinement described below. If any of these
   fails, nothing is claimed and the approval can still be used once the
   problem is fixed. A system whose kernel cannot enforce the file
   restrictions and the seccomp filter described below refuses to start the
   command.
2. It claims the approval and records the use. From here the approval is
   spent, even if the command cannot start, fails or times out.
3. It starts the command, confined, in its own process group, with a new
   empty private working directory (a randomly named directory under `run`
   in the state directory), an environment of only `PATH=/usr/bin:/bin` and
   `LANG=C`, and the value on standard input. The input is closed after the
   value, with no newline added.
4. It stops the command at the policy TTL or 60 seconds, whichever is
   shorter: first with SIGTERM to the group, then with SIGKILL two seconds
   later. When the command ends, anything it left running in its group is
   ended too, and the working directory is removed.
5. It shows the command's output and records the outcome with the exit
   code in the private audit notes.

The output is shown line by line, up to 64 KiB and 200 lines. Each
occurrence of the value, and of each nonempty line of a multi-line value,
is replaced with `<redacted>` before it is shown. Control characters are
removed. Only literal copies are replaced: a command that transforms the
value, for example by encoding it, can still print it. The result reports
the exit code, the signal, whether the time limit was reached, the run time
in milliseconds, the number of output bytes and whether output was cut. The
verb fails when the command does not exit with code 0.

The value is never put in an argument, the environment, a file, a log, an
audit note or the result. It is held in a buffer that is cleared when the
run ends, and passed to the command through its stdin pipe. What the
command does with the value is up to the command, within these limits.

The command runs under restrictions of its own, on top of the adapter's
sandbox. A short-lived thread in the adapter restricts only itself, with
Landlock and a seccomp filter, and then starts the command, which inherits
both. The adapter's other threads are not restricted. The command:

- may read the system library directories (`/usr`, `/lib`, `/lib32`,
  `/lib64`, the loader cache), `/dev/null`, `/dev/urandom` and its own
  program file, and nothing else: not the state directory, the policy, the
  source file of its own or any other secret, or the adapter's records;
- may execute only its own program and the ELF loader that program names;
- may write only its working directory, which is removed after the run;
- cannot create a socket of any family, so it has no network and cannot
  reach the daemon or another local service;
- cannot trace another process or read its memory, and, on Linux 6.12 or
  newer, cannot signal processes outside its own restrictions;
- can start copies of its own program. They run in the same process group
  under the same restrictions, and the time limit ends them all.

The file restrictions (what the command may read, execute and write,
truncation included) need Landlock ABI 3 (Linux 6.2) or newer. They and the
seccomp filter are required: a kernel that cannot enforce all of them does
not start the command, and the approval stays unused. Newer Landlock rules
are added where the kernel has them: TCP (ABI 4), ioctl on devices (ABI 5),
abstract Unix sockets and signals (ABI 6), and connecting to a Unix socket
file (ABI 9). On a kernel without them the command reaches no more sockets,
because the seccomp filter already stops it creating a socket of any
family, and the only devices it can open are `/dev/null` and
`/dev/urandom`. Before Linux 6.12 (ABI 6) it can send signals to other
processes of the same user, as any process can there. The daemon enables
this adapter on a kernel before Landlock ABI 9 only with
`--allow-unenforced`, because it cannot keep the adapter itself from
connecting to Unix socket files there.

Commands that need network access, other files or other programs cannot
work under these restrictions. List only programs you trust.

Other secrets commands wait while a command runs.

## Spawn-time secret injection

The adapter also advertises `provider.secret` so the daemon can resolve
`[apps.secret_env]` references when a person starts or restarts a managed app.
Only one enabled adapter may serve `provider.secret`. Spawn-time injection needs
OxidePM `0.6.0-rc.1` or newer. The adapter itself also runs on `0.5.0` for its
other commands; that daemon refuses a config file that sets `[apps.secret_env]`.

Configure the app with environment variable names mapped to policy secret
reference names:

```toml
[[apps]]
name = "api"
runtime = "cmd"
script = "/usr/bin/env"

[apps.secret_env]
DB_TOKEN = "Build.Token"
```

Then approve and launch from a human terminal:

1. `oxidepm secrets request Build.Token --purpose "Read build metadata" --app api`
   creates an inbox approval bound to the current policy and, when the app is
   already registered, its numeric app ID.
2. `oxidepm approvals approve ID` records human confirmation on a terminal.
3. A person runs `oxidepm start` or `oxidepm restart`. At launch, the daemon
   asks this adapter to resolve each reference in `[apps.secret_env]`.

Before returning a value to the daemon, the adapter:

- confirms the registered app's numeric ID, exact name, and current tags with
  the daemon and re-evaluates `policy.toml` (including `@tag` selectors);
- requires a single unambiguous approved, unexpired app grant for that secret
  and app (multiple approved request batches for the same secret and app fail
  closed without consuming any grant);
- invalidates older grants if `policy.toml` changed since the request, and
  still requires an explicit app-name rule for a pre-registration approval
  made before the app had a numeric ID;
- reads and validates the envfile value (6 to 8,192 UTF-8 bytes, no NUL byte)
  before claiming the approval, so a backend or bounds error leaves the
  approval unused;
- records durable claiming intent, consumes the approval once, and returns the
  value directly to the daemon for the child's initial environment.

Each child launch consumes one approval, so a later `oxidepm restart` needs a
fresh approval. Only human-origin launches may resolve `secret_env`; agent
actors and automatic restarts are refused by daemon policy without calling the
adapter. Secret values never enter saved app specs, `state.db`, `show`,
`show --reveal`, `status`, `uses.json`, daemon audit logs, or scrubbed app
stdout/stderr logs. Same-user processes can still read the child's initial
`/proc/<pid>/environ` once it is running.

## State-local envfiles

The read-only library backend accepts an absolute `path#KEY` pointer to
one file directly in the verified state directory. Use an owner-owned
regular UTF-8 file with mode `0600` and at most 64 KiB. The selected key
must occur once. Its value must be nonempty, NUL-free and meet the
configured byte minimum. Quoted values support escaped newlines.

The backend returns an opaque, non-serializable buffer for private
delivery. Owned read and parsed value buffers are cleared when released.
Parser intermediates, swap and copies held by other processes are outside
that guarantee.

The default OxidePM backup excludes adapter state, including these source
files. A whole-home backup may include them. The daemon's app `env_file`
setting is a separate configuration feature that can save environment
values in daemon state.

## Agent requests

An agent cannot invoke any `secrets` verb. Instead, an agent connected to the
daemon's `agent.sock` may file a handler-addressed `approval.request` for this
adapter with `handler: "secrets"`, `kind: "secrets.agent_request"`,
`subject: "<name> for <target>"`, `purpose: "<purpose>"`, and a JSON `payload`
of at most 1,024 characters:

- Run request: `{"name":"<name>","purpose":"<purpose>","mode":"run"}`
- App accounting request: `{"name":"<name>","purpose":"<purpose>","mode":"app","app":"<app>"}`

The payload accepts only those fields. Agents cannot request secret rotation,
cannot supply custom commands or arguments, cannot request multiple uses in one
approval, and never receive any secret value.

A person reviews and fulfills agent requests from their terminal:

1. `oxidepm secrets inbox [--offset N]` lists agent requests addressed to the
   secrets adapter (read-only; works with `--dry-run`).
2. `oxidepm secrets inbox show ID` validates the payload, its SHA-256 digest,
   subject, and purpose, and evaluates it against the current `policy.toml`
   without reading any envfile, consuming the approval, or starting a command
   (read-only; works with `--dry-run`).
3. `oxidepm approvals approve ID` records human confirmation on a terminal (or
   `oxidepm approvals deny ID` rejects it). The agent cannot approve or consume
   the request.
4. `oxidepm secrets accept ID` (live-only) re-checks the approval, payload
   binding, and current policy, prepares confinement before claiming the
   approval, consumes the approval once, and either runs the fixed policy
   command confined with the secret on stdin (`mode: "run"`) or records
   approval accounting with no value returned (`mode: "app"`).

If policy, command verification, or secret lookup fails, `secrets accept ID`
refuses before consuming the approval.

## Rotating a secret

A person can rotate a state-local envfile secret through the same approval
flow:

1. `oxidepm secrets rotate NAME` checks the policy entry, verifies that the
   envfile and key exist, prints the checklist of `dependants` in policy order
   (with control characters removed) followed by three reminders, and creates
   one approval bound to the reference name, key pointer, policy digest and
   current generation. Running with `--dry-run` prints the checklist only and
   creates no approval.
2. `oxidepm approvals approve ID` records confirmation from a terminal.
3. `oxidepm secrets rotate-apply ID` checks the binding, policy digest and
   current generation, verifies that the key appears once on a simple unquoted
   `KEY=value` line (quoted or multi-line values are refused with
   `unsupported_format`), generates a new `[A-Za-z0-9]` value of
   `rotate_length` characters from the OS random source, writes the updated
   file to a fresh `0600` temporary file in the state directory preserving
   every other line and comment byte for byte, consumes the approval once, and
   atomically renames and fsyncs the file and directory.

A failure before the approval is consumed leaves the approval usable and
removes the temporary file. A failure after the approval is consumed still
spends the approval.

Important limits of rotation:

- No dependants are updated automatically. Update every place listed in the
  checklist yourself; the old value stops working here as soon as rotation is
  applied.
- No host or account is contacted.
- There is no rollback. Old values are not kept.
- Private `rotations.json` (`0600` in the state directory) records each
  secret's `generation`, `rotated_at` timestamp, a per-secret random salt, and
  16-hex-character HMAC-SHA256 markers of the current and previous values so
  you can verify that the file holds a different value than before. The marker
  is only as private as the state directory. `oxidepm secrets status` shows
  `generation` and `rotated_at` per secret and never shows a marker.
- Generated values stay in zeroizing memory buffers and are never printed,
  logged, returned in command results or written to audit notes. The private
  audit log records `rotated NAME (approval ID): generation N`.

## Reference

See the [Secrets reference](../docs/recipes/secrets.md) and the
[Run agents without giving them your keys or your sudo password](../docs/recipes/agents-without-keys.md)
walkthrough for a short command summary and worked example.
