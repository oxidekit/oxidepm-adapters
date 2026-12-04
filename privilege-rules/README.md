# Privilege rule drafts

An agent that shares your Linux UID can change draft state and act as a person
on the daemon's main socket. An agent that can read your sudo password or
your terminal can bypass the intended workflow. Use a separate Linux identity
to isolate an untrusted agent from both the password and the human socket.

This optional adapter produces private, unvalidated sudoers drafts from the
operator's exact command entries. The service starts disabled after local
import. Its manifest allows opted-in read-only host access and filesystem
reads and writes confined to its state directory. It requires filesystem,
network and spawn enforcement. Network access and spawning are disabled.
The manifest grants no events, passed variables or pathname sockets.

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
and `._/@+-`. Built-in refusals include editors, pagers, interpreters, package
managers, command runners, archive and transfer tools, tracing and debugging
tools, and system and filesystem administration tools.

Use `oxidepm privilege-rules add ID --tag LABEL --reason REASON --expires RFC3339`
to select a configured entry. The expiry must be within 30 days.
Use `list`, `explain ID`, `remove ID` and `generate` with the same command.
The service writes a mode `0600` draft in the state's `generated` directory
and returns the SHA-256 of its exact bytes. Regeneration omits expired entries.
Expiry applies to regeneration. Previously copied drafts keep their content.

The draft uses `NOEXEC` and encodes an empty argument list explicitly.
Sudoers matches arguments as joined text. The adapter preserves the original
argument vector in state and validates its draft grammar. Executable identity,
file ownership and command safety require separate verification. `NOEXEC`
does not establish command safety.
