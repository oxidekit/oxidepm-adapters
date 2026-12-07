# Relay

Relay is an approval policy with an audit trail. Any process running as your
user can call `tmux send-keys` itself. Relay starts disabled and requires a
person to opt in.

## Setup

Use a running tmux server with an absolute socket path outside the OxidePM
data directory. Set `OXIDEPM_RELAY_TMUX_SOCKET` in the daemon's environment
before starting it. Run `OXIDEPM_RELAY_TMUX_SOCKET=/path/to/socket oxidepmd`,
or set the variable before an `oxidepm` command that starts the daemon.
For a service manager, set it in the service environment and restart
the daemon. `daemon.toml` has no environment table. The socket must belong
to the daemon user. Relay requires Landlock ABI 9 or later and tmux with
the `paste-buffer -S` option.

Enable Relay as a person with `oxidepm adapter enable relay`. In your
OxidePM data directory, write `adapters/state/relay/config.toml` and give
only your user write access.

```toml
expected = [{ exe = "/usr/bin/my-agent" }]
peers = ["teammate"]
max_bytes = 4096
```

Provide at least one absolute `exe` path. Relay compares its basename with
tmux's reported current command. The optional `argv_contains` is a literal
substring of the pane's recorded start command. Relay also checks the server
PID and the PID of the first process in the pane. The check uses command and
process metadata. A pane title alone never qualifies. These hints cannot
verify the executable's full path, current arguments, or the prompt's state.
A foreground switch in the last milliseconds before the paste is an
accepted risk.

## Send a message

1. Run `oxidepm relay request --target %0 --peer teammate --text 'message'`.
   To send from the outbox, use `--file NAME` in place of `--text`. This reads
   `outbox/NAME.txt` under the Relay state directory. A peer can leave a
   file there, and its contents remain untrusted.
2. Inspect the target pane yourself. The approval names the pane, peer, and
   sanitized byte count, and asks you to check that the terminal prompt is
   empty and focused on the expected agent. Make that check before running
   `oxidepm approvals approve ID`.
3. Run `oxidepm relay send ID` within five minutes. This consumes the approval
   once, then checks the foreground and attempts the paste. A refusal or
   delivery failure after consumption costs the approval. A paste can finish
   after the CLI disconnects if the approval was already consumed. Check
   the pane before creating a fresh request if tmux could not confirm
   delivery. A successful reply means tmux accepted the paste.

Relay accepts UTF-8 and defaults to 4 KiB of input, with an 8 KiB ceiling.
It removes terminal control sequences and invisible formatting and turns line
breaks and tabs into spaces. It pastes a single line with an untrusted-source
label inside one pair of bracketed-paste markers. **Enter is a later
release.** Inspect the resulting text before submitting it yourself.

`oxidepm relay status` lists pending or approved requests awaiting delivery.
`oxidepm relay cancel ID` removes the local message and cancels an approval
that is still pending in the inbox. An already-approved inbox entry can
remain visible until expiry. `oxidepm relay outbox` lists names and sizes of
up to 256 eligible regular files. Pass the basename without `.txt` to
`--file`. Names must start with an ASCII letter or digit and can also contain
dots, underscores, and hyphens. Symlinks and hard-linked files are refused.
The source file stays in the outbox.

Relay keeps sanitized messages in owner-only pending files and removes
them after consumption or cancellation. A running Relay also checks for
expired, denied, or otherwise ended requests every ten seconds and on status.
Relay's private `log.jsonl` records a 12-character digest prefix and the full
digest for each request and delivery. The daemon audit records generic Relay
notes and the approval transitions with their full digest. The digest binds
the pane, socket, recipient evidence, peer, sanitized text, and paste-only
decision. Relay reports metadata in status, approval text, and its logs.
Delivery uses a temporary tmux buffer that is deleted on paste. An
interruption that prevents cleanup can leave that buffer on the configured
server. Prefer outbox input when shell history or command-line arguments
would expose the message.

### Agent requests

Agents cannot invoke any `relay` verb. Instead, an agent can submit a
handler-addressed `approval.request` on `agent.sock` with `handler: "relay"`,
`kind: "relay.agent_paste"`, `subject: "paste to pane %N from LABEL"`, and a
JSON `payload` (at most 1,024 characters) containing `target`, `peer`, and
`text`. Unknown payload fields (including any Enter flag or file path) are
refused.

1. Run `oxidepm relay inbox` (optionally with `--offset N`) to list agent
   requests addressed to Relay, and `oxidepm relay inbox show ID` to inspect
   the sanitized single-line preview, payload SHA-256 digest, configured peer
   check, and target pane foreground check. Inspection never pastes.
2. Check the target terminal pane yourself, then approve the request from a
   terminal with `oxidepm approvals approve ID`.
3. Run `oxidepm relay accept ID` to deliver the approved text. Relay verifies
   the approval binding, payload digest, configured peer, sanitized text, and
   target pane foreground before atomically consuming the approval once. It
   pastes the sanitized single-line message with an untrusted-source label
   inside one pair of bracketed-paste markers and never sends Enter. Nothing
   is delivered automatically.

## What the manifest allows

Relay can paste text into terminal panes of one tmux server after your
approval. This release cannot press Enter. The only socket grant is for
`OXIDEPM_RELAY_TMUX_SOCKET`, and the only named helper it may spawn is
`tmux`. It has no IP network grant, receives no events, and requests read
host access for opted-in apps. Its filesystem read and write grants cover
only its state directory. It requests no access to `/proc`. Relay asks
the tmux server for pane metadata through the configured socket.

## Reference

See the [Relay reference](../docs/recipes/relay.md) and the
[Run agents without giving them your keys or your sudo password](../docs/recipes/agents-without-keys.md)
walkthrough for a short command summary and worked example.
