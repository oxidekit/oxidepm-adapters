# Secrets reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Secrets README](../../secrets/README.md) and
[SECRETS.md](../../secrets/docs/SECRETS.md).

## Purpose

`secrets` is policy, not a wall while agents run as the same user. It gives a
person human-only approvals, an audit trail, secret delivery on standard input
to one confined ELF command (Mode A), literal `<redacted>` output scrubbing,
and approval-gated rotation for state-local envfiles. With OxidePM 0.6.0-rc.1 or
newer it also resolves an app's `[apps.secret_env]` references when a person
starts or restarts the app (Mode B); see
[Spawn-time secret injection](../../secrets/docs/SECRETS.md#spawn-time-secret-injection).

## Grant

- **Host:** `read` level on `opted-in` apps (`admission = false`).
- **Events / env / sockets:** none.
- **Filesystem:** reads and writes `$STATE` only (`0600` private files).
- **Network:** none.
- **Spawn:** `any` (so the adapter can start the exact system ELF binary under
  `/usr` or `/lib` named in your private `policy.toml`, confined separately
  with Landlock and seccomp per run). Requires enforcement of `fs_read`,
  `fs_write`, and `network`.

## Config (`<OXIDEPM_HOME>/adapters/state/secrets/policy.toml`)

- Mode `0600`, max 64 KiB, one `[secret.<Name>]` table per reference.
- Keys: `backend = "envfile"`, `key = "/abs/state/values.env#VAR"`, `purpose`,
  `apps` (`["name", "@tag"]`), optional `exec` (resolved absolute ELF argv),
  `ttl_secs` (`1..3600`), `max_uses` (`1..1000`), `min_length` (`>= 6`),
  optional `dependants` (up to 16), optional `rotate_length` (`min_length..128`).

## Verbs

Manifest verb: `secrets` (`oxidepm secrets status | list | policy check | request NAME | use ID | cancel ID | rotate NAME | rotate-apply ID | inbox [show ID] | accept ID`).
`inbox` and `accept` are how a person handles
[requests filed by agents](../../secrets/docs/SECRETS.md#agent-requests).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/secrets.sha256")
oxidepm adapter import "$adapters_dir/secrets.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info secrets | jq -er '.fingerprint')
oxidepm adapter enable secrets --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info secrets | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

state="$OXIDEPM_HOME/adapters/state/secrets"
mkdir -p "$state"
chmod 0700 "$state"
printf 'TOKEN=REF-SECRET-12345678\n' > "$state/values.env"
chmod 0600 "$state/values.env"
bash_bin=$(realpath /usr/bin/bash)
cat > "$state/policy.toml" <<EOF
[secret.RefKey]
backend = "envfile"
key = "$state/values.env#TOKEN"
purpose = "Run reference check"
apps = ["demo"]
exec = ["$bash_bin", "-c", "IFS= read -r -d '' v; echo seen=\$v"]
dependants = ["worker-a"]
ttl_secs = 90
EOF
chmod 0600 "$state/policy.toml"

oxidepm --json secrets policy check | jq -r '.result.entries'
oxidepm --json secrets list | jq -r '.result.secrets[0].name'
req_id=$(oxidepm --json secrets request RefKey --purpose "Run reference check" --run | jq -er '.result.requests[0].id')
printf 'approve\n' | script -qec "oxidepm approvals approve $req_id" /dev/null >/dev/null
oxidepm secrets use "$req_id" | head -n 1
cancel_id=$(oxidepm --json secrets request RefKey --purpose "Run reference check" --run | jq -er '.result.requests[0].id')
oxidepm --json secrets cancel "$cancel_id" >/dev/null
rot_id=$(oxidepm --json secrets rotate RefKey | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $rot_id" /dev/null >/dev/null
oxidepm --json secrets rotate-apply "$rot_id" | jq -r '.result.generation'
oxidepm --json secrets status | jq -r '.result.rotations[0].generation'
```

```expect
1
RefKey
seen=<redacted>
1
1
```

## Limits

- Policy, not a wall while agents run as the same user: any process sharing
  your Linux UID without `OXIDEPM_ACTOR` can read `values.env`, edit
  `policy.toml`, and call the daemon's human socket. Use separate Linux users
  for OS-level separation.
- State-local `envfile` backend only; `pass`/GPG stores and token minting are
  not built.
- A value injected with Mode B is in the app's environment, which processes
  running as your user can read.
