# Artifacts

Artifacts keeps a list of paths that must not be deleted, and checks files
against it. It runs as an OxidePM tool adapter on Linux only. This release has
one command group, `protect`. Later releases add more to the same adapter.

## What its grant allows

`oxidepm adapter enable artifacts` asks for the following, and nothing else:

| Grant | Value | Used for |
| --- | --- | --- |
| fs read | the directory a command is run from, and the adapter state directory | resolving the paths given to `protect check` |
| fs write | the adapter state directory only | the list and its history |
| network | none | the sandbox must enforce this |
| spawn | none | the sandbox must enforce this |
| host | read, opted-in apps only | only to ask for and use an approval when a rule is removed |

In this release the adapter reads only the directory a command was started
in and its own state. It writes only its own state. It cannot delete or change
any file it checks. The sandbox must enforce the network, read, write and spawn
limits, or the adapter does not start.

## Commands

| Command | Result |
| --- | --- |
| `oxidepm artifacts protect add PATTERN --reason TEXT [--owner NAME]` | Protect a path or a glob. Human actors only. `--dry-run` previews it. |
| `oxidepm artifacts protect list` | Show the rules. |
| `oxidepm artifacts protect check [--] PATH...` | Say whether each path is protected. Exit code 0 when none is, 3 when at least one is, 1 on an error, 2 on a usage error. |
| `oxidepm artifacts protect export` | Print the rules as TOML text. |
| `oxidepm artifacts protect verify` | Replay the history and check the stored list against it. |
| `oxidepm artifacts protect remove-request ID` | Ask for a human approval to remove a rule. Human actors only. |
| `oxidepm artifacts protect remove ID APPROVAL_ID` | Remove a rule with an approved request. Human actors only. |

Use the global `--json` flag for complete results.

## The list

A rule has an id (`r-` and eight hex digits taken from the pattern), a pattern,
a one-line reason of at most 256 bytes, an owner of at most 32 letters, digits,
dots, hyphens or underscores, and the time it was added. The list holds at most
512 rules.

A pattern is either an absolute path or a glob. It starts with `/`, is at most
1024 bytes long, and is stored with `.`, `..`, repeated and trailing slashes
cleaned away. A glob may use `*`, `**` and `?`. Braces, brackets and
backslashes are refused. `*` and `?` do not cross a `/`. A pattern with no fixed
path component, such as `/` or `/**`, is refused as too broad.

A rule protects the path it names and everything below it. Paths are compared by
whole components, so `/a/b` does not cover `/a/bc`. A glob protects every path
that it matches and everything below those.

Before a path is judged, it is made absolute against the directory the command
runs from. Then every symbolic link is followed, including links that point at
a path that does not exist yet. Parts of the path that do not exist are added
as written, and `..` is applied in text after the last existing part. The path
is judged both as resolved and as given, and it is protected if either
matches. A rule that names a path is also compared under the real path it
leads to. A symlink in an unprotected directory that points into a protected
one is protected. A link loop or an unreadable part is reported as "could not
be fully resolved", and the path is judged as far as it was resolved.

Hard links are not detected. A second hard link to a protected file, placed
outside every rule, is not protected.

## Storage

The state directory holds `protected/history.jsonl`, a record of every add and
remove chained by checksum, and `protected/protected.toml`, a copy of the list
the history produces. All reads replay the history and refuse to answer when the
copy differs, so editing the list by hand does not free a path. `protect verify`
names the first damaged history line, or says that the copy was edited. An
interrupted write is completed by the next command. The files are private to
their owner and are not opened through symbolic links.

`protect export` prints the same text as `protected.toml`. Other programs can
read the list from that text.

## Who may change the list

Only a human actor may add a rule, request a removal or remove a rule. The
daemon reports the actor of every call, and the verbs are of the caution tier,
so the agent socket is refused before the adapter runs. The adapter checks the
actor again.

Removal always needs a person to approve it:

```sh
oxidepm artifacts protect remove-request r-1a2b3c4d
oxidepm approvals approve APPROVAL_ID
oxidepm artifacts protect remove r-1a2b3c4d APPROVAL_ID
```

The request is bound to the rule by a SHA-256 digest of its stored form. The
approval can be used once, only by this adapter, and only for that rule. A
removal without an approval id is refused. The history records the actor, the
approval id, the digest and who approved. If the adapter stops after the approval
is used and before the removal is recorded, ask for a new approval.

## Limits of the protection

The list is a policy, not a wall. It tells a program that cooperates whether a
path may be deleted. It does not stop a process of the same user from deleting
the files or the state directory itself.

A rule does not protect the parents of its path: deleting a directory that holds
a protected path is for the caller to refuse, for example by checking that
directory too. Add a rule for the parent if it must stay.
