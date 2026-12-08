# Secrets adapter: policy, not a wall

This adapter is policy, not a wall while agents run as the same user. What it
does give you is human-only approvals, an audit trail, secret values kept out
of argv, environment and logs, and confinement of each approved command.

Linux only.

## Why it is policy, not a wall

When an agent or tool runs under your own Linux user account, the operating
system grants that process the same file and socket permissions you have.
Without OS-level user separation, a same-user process that does not declare an
agent identity can open files in the adapter state directory, edit
`policy.toml`, and call the daemon's human socket directly.

By contrast, a process that declares `OXIDEPM_ACTOR=ai:...` (or uses the agent
socket) is refused by OxidePM's policy gate for every secrets verb.

## Same-user demonstration

The integration test suite (`secrets/tests/limit.rs`, integration-tested
against a real daemon fixture) demonstrates both halves of this boundary:

1. A plain same-user process that declares no agent identity reads the envfile
   value directly with no approval in the inbox, reads and edits `policy.toml`,
   and runs `oxidepm secrets status` as a person, seeing the updated policy
   digest.
2. The same process declaring `OXIDEPM_ACTOR=ai:demo` is refused by every
   secrets verb (`status`, `list`, `policy check`, `request`, `use`, `cancel`,
   `rotate`, and `rotate-apply`), leaving the envfile and approvals unchanged.

Observed test output (`cargo test -p oxidepm-adapter-secrets --test limit -- --nocapture --test-threads=1`):

```text
test same_user_process_declaring_ai_actor_is_refused_by_every_secrets_verb ... ai:demo status -> refused (exit 1)
ai:demo list -> refused (exit 1)
ai:demo policy check -> refused (exit 1)
ai:demo request -> refused (exit 1)
ai:demo use -> refused (exit 1)
ai:demo cancel -> refused (exit 1)
ai:demo rotate -> refused (exit 1)
ai:demo rotate-apply -> refused (exit 1)
ok
test same_user_process_without_agent_identity_can_read_secret_edit_policy_and_run_status ... envfile_read=TOKEN=demo-same-user-value-0001
policy_edited=yes
status_exit=0
status_policy_matches_edit=yes
ok
```

## Agent requests

An agent still cannot invoke any `secrets` verb (`status`, `list`,
`policy check`, `request`, `use`, `cancel`, `rotate`, `rotate-apply`, `inbox`,
`inbox show`, or `accept`). When an agent needs a secret-backed run or app
accounting grant, it submits a handler-addressed `approval.request` on
`agent.sock` with `handler: "secrets"`, `kind: "secrets.agent_request"`, and a
strict JSON payload naming the secret, purpose, and target (`mode: "run"` or
`mode: "app"` with `app`).

A person inspects pending requests with `oxidepm secrets inbox` and
`oxidepm secrets inbox show ID`, approves on a terminal with
`oxidepm approvals approve ID`, and fulfills once with
`oxidepm secrets accept ID`. Agents cannot approve or consume their own
requests, cannot request secret rotation, cannot supply custom commands or
arguments, and never see secret values.

## Spawn-time secret injection

Apps configured with `[apps.secret_env]` receive resolved values from this
adapter at launch through the daemon-to-adapter `provider.secret` method.
A person requests an app grant with
`oxidepm secrets request NAME --purpose TEXT --app APP`, approves it on a
terminal with `oxidepm approvals approve ID`, and launches or restarts the app
with `oxidepm start` or `oxidepm restart`. Each child launch consumes one
approval; restarting again requires a fresh approval.

Before returning a value, the adapter re-checks the registered app ID, name,
and tags against the current `policy.toml`, invalidates grants whose policy
binding drifted, refuses ambiguous multiple approved batches without consuming
any grant, and validates the envfile value (6 to 8,192 UTF-8 bytes, no NUL)
before consuming the approval. Pre-registration approvals created before an app
has a numeric ID still require an explicit app-name rule rather than a `@tag`
rule. Non-human actors (such as `OXIDEPM_ACTOR=ai:...`) are refused when
starting or restarting apps with `secret_env`, and secret values stay out of
`show`, `status`, scrubbed app logs, `uses.json`, daemon audit logs, and
`state.db`. Once the child starts, same-user processes can still read its
`/proc/<pid>/environ`.

## Real separation

This adapter does not provide real user-level secret isolation. Enforcing a
hard boundary between untrusted agents and stored secrets would require:

- A broker running under its own dedicated Linux user account (separate UID)
  so same-user agent processes cannot read its memory, files, or sockets.
- A passphrase-protected key held only by that broker process, never readable
  directly by the agent's user account.
- An agent sandbox that explicitly denies access to the secret store path and
  to the broker's private files.
- Touch-to-approve (or an equivalent out-of-band hardware confirmation path)
  for high-risk secrets so a same-session process cannot forge confirmation.

None of those mechanisms are provided by this adapter.
