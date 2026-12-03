# OxidePM adapter kit

The kit provides shared helpers for optional adapters whose verbs run only for
human actors. A process running under the daemon's Linux UID can act as a person
on the main socket and modify local state. Use a separate Linux UID or a
container with access limited to the agent socket when you need isolation from
an untrusted agent.

Add the kit to an adapter in this workspace:

```toml
[dependencies]
oxidepm-adapter-kit = { path = "../kit" }

[dev-dependencies]
oxidepm-adapter-kit = { path = "../kit", features = ["testing"] }
```

Declare each verb as caution or dangerous and leave `ai_driven` false. Users
enable the adapter through the existing grant prompt. In the verb handler, call
`actor::require_human` with the actor from the daemon and
`actor::require_live` before making changes. Use
`manifest_check::assert_guarded_manifest` in tests to check your manifest. Its
allowances name any additional write paths, passed variables, higher host
access, and the sandbox restrictions the adapter requires.

Use `approval::kind("repo", "publish")` to name an action and
`scrub::digest_hex` to hash the exact bytes it will use. Request approval
through `ApprovalClient` with a subject and purpose safe to display in the
approval inbox. The person decides it with `oxidepm approvals approve ID` at
a terminal. Recheck the action and consume the matching approval immediately
before applying it. Each approval can be consumed once. The adapter owns any
locking needed to keep the action unchanged between the check and the effect.

Use `StateDir` with the state path supplied by the daemon and pass an explicit
byte cap on each read. Format external text with `scrub::Untrusted` before
displaying it. Send audit notes for decisions the daemon cannot observe using
adapter-authored text free of values, peer text, and paths outside its state
directory.

The kit is a library. Adapter-specific policy lives in the adapter that uses it.
