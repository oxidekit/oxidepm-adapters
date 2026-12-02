# Runs kit

`oxidepm-adapter-runs-kit` provides shared helpers for verbs that need human
approval, validate remote arguments, or inspect and remove local trees.

## Approval for a verb

Build a `Plan` from the action the verb will carry out. Use a stable lowercase
kind, a short description of the action, and JSON fields that include every
command, argument, destination, and path the verb will use. Include any
execution options that affect the action. Build and execute from the same
validated data so the digest covers what actually runs. Keep secrets out of
the subject and purpose. Make dry-run the default for remote and destructive
actions.

- For a dry run, show the plan and stop. The approval gate refuses dry-run
  inbox calls.
- For a live call without an approval ID, use `Gate::request`, print the returned
  ID, and stop. Ask the person to run `oxidepm approvals approve ID` in a
  terminal.
- On a second live call with `--approval ID`, rebuild the plan and call
  `Gate::consume` immediately before acting. Execute only after a successful
  claim. The daemon checks the binding and allows one claim for each approval.
  A changed plan needs a new approval.

Use the SDK host from a blocking verb task on the adapter's Tokio runtime.
Pass the adapter name and the actor from the invocation to the gate.

## Paths and cleanup

`confine` checks local paths, including resolved prefixes. `confine_remote`
checks absolute remote paths lexically. The remote verb must enforce any
filesystem restrictions on the destination machine.

Use `list_tree` to preview a local tree. It returns relative entries in path
order, with logical sizes for regular files and zero for directories, links,
and special files. Bind the intended root and any input that determines the
deletion to the plan. Keep the tree and its ancestors under the verb's control
from the final plan through execution.

`remove_tree` requires a real directory strictly inside a symlink-free base.
It removes links as entries and uses Linux mount IDs to enforce the boundary.
The report counts non-directory entries, directories including the root, and
logical regular-file bytes. An error can leave the tree partially removed.
