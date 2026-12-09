# Privilege rules reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Privilege rules README](../../privilege-rules/README.md).

## Purpose

This feature is worthless while an agent can read your sudo password or
terminal, or run as you. `privilege-rules` drafts narrow `NOPASSWD: NOEXEC:`
sudoers files for operator-selected fixed commands, enforces a built-in deny
list, requires human approval before printing manual `sudo visudo -cf` install
instructions, and audits drift and expiry from your attestations.

## Grant

- **Host:** `read` level on `opted-in` apps (`admission = false`).
- **Events / env / sockets:** none.
- **Filesystem:** reads and writes `$STATE` only.
- **Network / spawn:** none (`network = none`, `spawn = none`). Requires
  enforcement of `fs_read`, `fs_write`, `network`, and `spawn`.

## Config (`<OXIDEPM_HOME>/adapters/state/privilege-rules/`)

- `commands.json` (`0600`): `grantee` and `commands` (`id`, absolute `program`,
  literal `args`, `run_as`).
- Optional `audit-config.json` (`0600`): `audit_interval_minutes` (`>= 10`,
  default `360`), `attest_max_age_days` (default `14`), `expiring_soon_days`
  (default `3`).
- Optional `proposals/*.json`: lowercase `<name>.json` (`<= 4 KiB`, up to 32).

## Verbs

Manifest verb: `privilege-rules` (`oxidepm privilege-rules list | add | remove | generate | explain | proposals | adopt | inbox [show ID] | accept ID --tag TAG | request | check | attest | audit | status`).
`inbox` and `accept` are how a person handles
[requests filed by agents](../../privilege-rules/README.md#agent-requests-over-the-approval-inbox).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/privilege-rules.sha256")
oxidepm adapter import "$adapters_dir/privilege-rules.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info privilege-rules | jq -er '.fingerprint')
oxidepm adapter enable privilege-rules --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info privilege-rules | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

state="$OXIDEPM_HOME/adapters/state/privilege-rules"
mkdir -p "$state/proposals"
chmod 0700 "$state" "$state/proposals"
cat > "$state/commands.json" <<'EOF'
{
  "grantee": "operator",
  "commands": [
    {"id": "REPORT", "program": "/opt/fixture/report", "args": ["status"], "run_as": "root"}
  ]
}
EOF
chmod 0600 "$state/commands.json"
for _ in $(seq 1 30); do
    if oxidepm --json privilege-rules status 2>/dev/null | jq -e '.result.last_audit | type == "string"' >/dev/null; then
        break
    fi
    sleep 0.2
done

expires=$(date -u -d '+5 days' '+%Y-%m-%dT%H:%M:%SZ')
oxidepm --json privilege-rules add REPORT --tag daily --reason "Status check" --expires "$expires" >/dev/null
oxidepm --json privilege-rules list | jq -r '.result.rules | length'
oxidepm --json privilege-rules explain REPORT | jq -r '.result.id'
sha=$(oxidepm --json privilege-rules generate | jq -er '.result.sha256')
oxidepm --json privilege-rules proposals | jq -r '.result.proposals | length'
req_id=$(oxidepm --json privilege-rules request --purpose "Install rule" | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $req_id" /dev/null >/dev/null
oxidepm --json privilege-rules check "$req_id" | jq -r '.result.validation'
oxidepm --json privilege-rules attest "$sha" | jq -r '.result.digest == "'"$sha"'"'
oxidepm --json privilege-rules audit | jq -r '.result.rate_limited'
oxidepm --json privilege-rules remove REPORT >/dev/null
oxidepm --json privilege-rules list | jq -r '.result.rules | length'
```

```expect
1
REPORT
0
checked
true
true
0
```

## Limits

- Never invokes `sudo` or `visudo` and cannot read `/etc/sudoers.d/`; audit
  relies on operator digest attestations.
- Any process sharing your Linux UID can edit `$STATE` or use the main socket;
  use a separate Linux account to isolate untrusted agents.
