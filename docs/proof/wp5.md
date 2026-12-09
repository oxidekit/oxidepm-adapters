# Container proof: secrets, repo, privilege-rules and relay

This record documents the container proof suite for the optional `secrets`,
`repo`, `privilege-rules`, and `relay` adapters, run with the real `oxidepmd`
daemon and `oxidepm` CLI inside fresh Linux containers with `--network none`.

## How to run

Validate the runner, scenario script, Dockerfile stages, judge rules, and
adapter README command references without Docker:

```sh
./scripts/container-wp5-test.sh --selftest
```

Run the full container proof on an x86_64 Linux host with Docker, Rust,
Python 3, `jq`, and Landlock ABI 9 or later (with the core `oxidepm` repository
checked out alongside this repository as `../oxidepm`):

```sh
./scripts/container-wp5-test.sh --arch x86_64 <private-work-directory> <cargo-target-directory>
```

The runner builds locked release binaries offline from vendored dependencies,
packages local adapter archives with `SHA256SUMS`, runs seven isolated
scenarios as an unprivileged user inside a fresh `debian:bookworm-slim`
container (with `tmux` 3.8 built from pinned upstream source for
`paste-buffer -S`), writes `wp5-result.json` and `wp5-features.json`, and
judges the run on the host with `oxidepm artifacts judge` against
[`scripts/wp5-judge.toml`](../../scripts/wp5-judge.toml).

## Proof results

Environment verified on x86_64 Linux:

- Sandbox: `landlock_abi = 11`, `landlock_unix_connect = true`, `seccomp = true`,
  `no_new_privs = true`, `ptrace_scope = 1`
- Container network: `--network none` (loopback only)
- Verdict: `7/7 PASS`, `0` surviving child processes, host judge verdict `pass`
  (`proof_class = "container"`, `allow_unenforced = false`)

| Scenario / feature | Proof level | What the scenario verifies |
|---|---|---|
| `off_by_default` | `container-tested` | `secrets`, `repo`, `privilege-rules`, and `relay` start disabled after local pinned-hash import, refuse verbs while disabled, require explicit consent (`--yes` refused for broad-permission adapters; bare enable refused for `privilege-rules`), and surface boundary warnings in `adapter info`. |
| `secrets` | `container-tested` | Policy check, list, and status; Mode A human-only approval (`request`, terminal `approve`, `use`); confined approved-command stdin delivery (Landlock blocks opening `values.env`, minimal environment `PATH=/usr/bin:/bin` and `LANG=C`, literal `<redacted>` output scrubbing, single-use consumption, zero secret leakage across outputs, audit logs, and state files); `cancel`; dry-run rotation checklist; `rotate` + terminal `approve` + `rotate-apply` (`0600` atomic update preserving unrelated lines, `0600` `rotations.json` generation and 16-hex markers omitted from `status`); AI actor refusal across all verbs. |
| `secrets_limit` | `container-tested` | Same-user boundary demonstration: a process running as the same Linux user without `OXIDEPM_ACTOR` reads `values.env` directly, edits `policy.toml`, and runs `oxidepm secrets status` against the edited policy with zero approvals; a same-user process setting `OXIDEPM_ACTOR=ai:demo` is refused across all verbs. |
| `repo_gates_bundle` | `container-tested` | Report-only `frozen` and `size` verdicts against local Git fixtures (exit `0` on violations, exit `2` on error); `bundle create` and `bundle verify` happy path with `0600` `bundle-audit` receipts; tampered, missing-ancestry, and disallowed-author refusal codes (`BAD_DIGEST`, `BAD_ANCESTRY`, `BAD_AUTHOR`). Runs with a container-local test manifest adding fixture repository paths while leaving the shipped `repo/manifest.json` unchanged. |
| `repo_ci` | `container-tested` | Read-only CI watcher against in-container loopback HTTP servers (`127.0.0.1:0`): failing-line extraction with ANSI/control scrubbing and line/count caps (`truncated: true`), `untrusted_remote_text: true`, `alert_echo: false`, write-scope token refusal (`WRITE_TOKEN_REFUSED` for write scope header and push permission), unlisted-host refusal (`host_not_allowed`), HTTP 302 redirect refusal (`redirect_refused` with zero requests to the redirect target), AI actor refusal before any network call, and zero canary token leakage. Runs with a container-local test manifest adding `127.0.0.1` while leaving `repo/manifest.json` pinned to `api.github.com`. |
| `privilege_rules` | `container-tested` | `commands.json` loading and startup audit; built-in deny-list refusal of shell, interpreter, and wildcard proposals; `add`, `list`, and `generate` (`0600` draft with matching SHA-256); human approval (`request`, terminal `approve`, `check` using the built-in validator with `spawn = none`, printing `sudo visudo -cf` manual install instructions and never invoking `visudo`); `attest` and `audit` rate-limit, drift, and expiring-soon detection and drift resolution; AI actor refusal across all verbs. |
| `relay` | `container-tested` | `OXIDEPM_RELAY_TMUX_SOCKET` passed through daemon environment to a real throwaway `tmux` 3.8 server inside `--network none`; ANSI/control/newline sanitization; single-line bracketed paste (`\x1b[200~`...`\x1b[201~`) with untrusted-source prefix and zero CR/LF (paste-only, no Enter); human approval (`request`, terminal `approve`, `send`); unapproved, consumed, and expired refusals; `outbox`, `status`, and `cancel`; AI actor refusal across all verbs. |
| Engine views recipe | `manual-recipe` | Shipped as a manual script and guide in the core repository (`scripts/engine-view.sh` and `docs/recipes/engine-views.md`), not as an adapter. |

## What is not proven

- **No real GitHub API or external CI call:** `repo_ci` runs inside
  `--network none` against an in-container loopback HTTP stand-in using a
  container-local test manifest copy. Shipped `repo/manifest.json` remains
  pinned to `api.github.com`.
- **No real `sudo visudo` or `/etc/sudoers.d/` install:** `privilege-rules`
  runs with `spawn = none` and validates file shape with its built-in guard;
  syntax checking with `visudo` and installation into `/etc/sudoers.d/` remain
  manual operator steps.
- **No `pass` or GPG secret store:** Only the state-local `envfile` backend is
  built and tested in this cut.
- **No multi-user OS isolation test:** The container scenarios run under one
  unprivileged Linux account, and `secrets_limit` demonstrates that policy
  alone is not a security boundary within the same UID. Real isolation
  requires separate Linux accounts.
- **No `aarch64` container run on x86_64 hosts:** Full sandbox enforcement
  proof on `aarch64` requires a native ARM64 Linux runner with Landlock ABI 9
  or later and seccomp.

## Not built, parked, or deferred

The following items are out of scope for this cut and are neither built nor
claimed by this proof. Rows marked built later were built after this proof was
run, and its results do not cover them.

| Item | Status | Notes |
|---|---|---|
| Token minting helper | Parked (not built) | Not implemented in this cut. |
| Review-snapshot Git push publisher | Parked (not built) | Not implemented in this cut. |
| Engine-views adapter | Parked (no-go) | Replaced by the manual core recipe (`scripts/engine-view.sh` and `docs/recipes/engine-views.md`). |
| Core spawn-time secret injection (Mode B) | Built later (0.6.0-rc.1) | Not covered by this proof. See the [agents recipe](../recipes/agents-without-keys.md#not-run-above-app-environments-and-agent-requests). |
| Agent-addressed approval requests for optional adapters | Built later (0.6.0-rc.1) | Not covered by this proof. See the [agents recipe](../recipes/agents-without-keys.md#not-run-above-app-environments-and-agent-requests). |
| `pass` / GPG backend for `secrets` | Not built | Current cut ships the state-local `envfile` backend only. |
