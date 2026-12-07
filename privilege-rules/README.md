# Privilege rules

This feature is worthless while an agent can read your sudo password or terminal, or run as you.

An agent that shares your Linux UID can change draft state and act as a person
on the daemon's main socket. Use a separate Linux identity to isolate an
untrusted agent from your password, terminal, and the human socket.

This optional adapter produces private sudoers drafts for operator-selected
commands. The service starts disabled after local
import. Its manifest allows opted-in read-only host access and filesystem
reads and writes confined to its state directory. It requires filesystem,
network and spawn enforcement. Network access and spawning are disabled.
The manifest grants no events, passed variables or pathname sockets.

## Rules

Place an owner-only `commands.json` in the state directory with one grantee
and a list of uniquely named commands. Each entry fixes the absolute program
path, ordered argument vector and one run-as user. For example:

```json
{
  "grantee": "operator",
  "commands": [
    {
      "id": "SAMPLE",
      "program": "/opt/fixture/sample-report",
      "args": ["status"],
      "run_as": "root"
    }
  ]
}
```

Use uppercase letters, digits and underscores for IDs and ordinary lowercase
Linux user names for identities. Paths use letters, digits, slash, dot, dash
and underscore. Argument tokens are nonempty and may contain letters, digits
and `._/@+-`.

## Deny list

Built-in refusals include editors, pagers, interpreters, package
managers, command runners, archive and transfer tools, tracing and debugging
tools, and system and filesystem administration tools.

Use `oxidepm privilege-rules add ID --tag LABEL --reason REASON --expires RFC3339`
to select a configured entry. The expiry must be within 30 days.
Use `list`, `explain ID`, `remove ID` and `generate` with the same command.
The service writes a mode `0600` draft in the state's `generated` directory
and returns the SHA-256 of its exact bytes. Regeneration omits expired entries.
Expiry applies to regeneration. Previously copied drafts keep their content.

Sudoers matches arguments as joined text. The adapter preserves the original
argument vector in state. Existing entries with an empty argument list or a
non-root run-as user can still produce private drafts. The approval workflow
requires a root run-as user and at least one literal argument, with no
parent-directory components.

## Asking for a privileged command

A person or agent with access to the state's `proposals` directory can drop
a JSON file there. Use a name like `daily-report.json` with 1–40 lowercase
letters, digits or dashes before the extension. The adapter lists up to 32
regular proposals of at most 4 KiB each.

```json
{
  "program": "/opt/fixture/sample-report",
  "args": ["status"],
  "runas": "root",
  "reason": "Read the report status.",
  "ttl_hours": 24
}
```

`oxidepm privilege-rules proposals` displays cleaned proposal text. A person
can run `oxidepm privilege-rules adopt daily-report --tag daily` to validate
and add the command with a lifetime of 1–720 whole hours. The adapter moves
the accepted file to `proposals/adopted/`. Configure the grantee in
`commands.json` before adopting a proposal. Use an empty `commands` array
if all commands will come from proposals.

### Agent requests over the approval inbox

An agent on `agent.sock` cannot invoke any `privilege-rules` command or
consume handler-addressed approvals. Instead, it can submit a handler-addressed
core `approval.request` with `"handler": "privilege-rules"`,
`"kind": "privilege.proposal"`, `"subject": "<program> as <runas>"`, and a
JSON `"payload"` of at most 1,024 characters using the same `program`, `args`,
`runas`, `reason`, and `ttl_hours` fields shown above.

A person reviews and adopts these requests from the CLI:

1. Run `oxidepm privilege-rules inbox [--offset N]` to list pending and recent
   agent proposals, and `oxidepm privilege-rules inbox show ID` to inspect
   cleaned fields and check the built-in deny list and shape rules without
   changing state.
2. Approve or deny the request from a terminal with `oxidepm approvals approve ID`
   or `oxidepm approvals deny ID`.
3. Run `oxidepm privilege-rules accept ID --tag TAG` to re-check the deny list,
   shape rules, and draft limits, consume the approval once, and save the rule
   as a private draft in `rules.json`.

Adopting a proposal creates only a private draft rule. The existing flow still
gates installation:

1. Run `oxidepm privilege-rules request [--purpose TEXT]` to generate a file
   and request a ten-minute approval for its SHA-256 digest.
2. Review the generated file and the executables and arguments it grants.
   Run `oxidepm approvals approve ID` from a terminal.
3. Run `oxidepm privilege-rules check ID`. It compares the current rules
   and the file's bytes against the approved digest and uses the approval once.
   An obsolete pending request is cancelled. An obsolete approved request
   is consumed without producing installation instructions.
## Installing by hand

Follow the checked file's printed commands to run `sudo visudo -cf FILE`,
verify the digest, install the checked file and validate the complete
sudoers configuration. The adapter's built-in guard checks the file shape.
Your `visudo` command checks sudoers syntax. The adapter's sandbox blocks
process spawning. Only a person runs `visudo` or installs a file. Approved files contain comments, blank lines and one
`NOPASSWD: NOEXEC:` rule per fixed command. The built-in deny list refuses
known command families. Confirm executable identity, ownership, and command
safety before approving a file. Replace the installed copy when rules expire.
Generating a new draft or removing a rule changes only private adapter state.

## Attestation and audit

After installation, run the printed `sudo sha256sum` and paste its digest into
`oxidepm privilege-rules attest HEX`. Use all 64 lowercase hexadecimal
characters. An optional `--note TEXT` is cleaned and limited to 80 characters.
The receipt records your digest, the digest of the latest generated file,
and the time of your attestation.

Use `oxidepm privilege-rules status` for the latest audit items and their ages.
The JSON status includes the last run's transitions.
Use `oxidepm privilege-rules audit [--json]` to run an audit. The audit reports
new, worsening and resolved items for missing or stale attestation, drift,
rules expiring soon and expired rules in a recognized attested copy. An audit
runs at startup and every six hours by default. Manual and scheduled runs
share a ten-minute rate limit.

Place an owner-only `audit-config.json` in the state directory and restart
the adapter to change these defaults.

```json
{
  "audit_interval_minutes": 360,
  "attest_max_age_days": 14,
  "expiring_soon_days": 3
}
```

The audit interval must be at least ten minutes. Both day thresholds must
be positive.

The installed file contents are not readable by the adapter. The audit
relies on your attestation and cannot detect edits, deletion, or other
drop-ins independently. When your digest matches a known draft, the audit
can track the expiry dates of the rules it contained. To replace expired
rules, generate and approve a fresh file, install it, and attest the new
digest. If you change the grantee, check the prior drop-in separately.

## Reference

See the [Privilege rules reference](../docs/recipes/privilege-rules.md) and the
[Run agents without giving them your keys or your sudo password](../docs/recipes/agents-without-keys.md)
walkthrough for a short command summary and worked example.
