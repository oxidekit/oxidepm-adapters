# Ledger reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Ledger README](../../ledger/README.md).

## Purpose

Ledger maintains named roadmaps, decisions, and stage sign-offs in an
append-only hash-chained journal where step moves require new structured
evidence, redraws record before/after percentage jumps, live feeders report
counts without moving dots, and public exports strip private fields.

## Grant

- **Host:** `read` level on `opted-in` apps (used for status feeders and
  consuming approvals).
- **Events:** none.
- **Filesystem:** reads and writes only its own `$STATE` directory.
- **Network / spawn:** none (`network`, `fs_read`, `fs_write`, `spawn` must be enforced).

## Config keys and storage

Ledger has no separate `config.toml`; definitions live in `$STATE/ledgers/<name>/`
(`current.json`, `history.jsonl`, `feeders.json`, `decisions.jsonl`,
`roads/1.json`). Optional file feeders read mode-0600 JSON files in
`$STATE/feeds/`; optional morning report inputs live in `$STATE/feeds/report/`.

## Verbs

Manifest verb: `ledger` (`show`, `stale`, `add`, `set`, `undo`, `history`,
`verify`, `road`, `stage`, `feeder`, `proposals`, `accept`, `decision`, `lint`,
`export`, `report`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/ledger.sha256")
oxidepm adapter import "$adapters_dir/ledger.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info ledger | jq -er '.fingerprint')
oxidepm adapter enable ledger --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info ledger | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done
now_ms=$(( $(date +%s) * 1000 ))
sha=$(printf 'ok' | sha256sum | awk '{print $1}')
row=$(jq -cn --argjson ts "$now_ms" --arg sha "$sha" '{
  id:"core", title:"Core checks", group:"Main", stage:"Build", weight:2, steps:5,
  state:"running", detail_public:"Halfway", detail_private:"hidden", locked:false,
  updated_by:"operator", updated_at:$ts, depends_on:[],
  evidence:[{kind:"gate", ref:"ci.json", checksum:$sha}], feeder:null, last_moved:$ts
}')
oxidepm ledger add demo "$row" >/dev/null
oxidepm --json ledger show demo | jq -r '.result | "percent=\(.percent) rows=\(.rows | length)"'
oxidepm ledger export demo --format bar | jq -r '.text'
oxidepm --json ledger decision add demo 2026-12-01 "Keep Linux only" >/dev/null
oxidepm --json ledger verify demo | jq -r '.result | "verified=\(.verified) records=\(.records) decisions=\(.decision_records)"'
```

```expect
percent=50 rows=1
demo 50%
verified=true records=1 decisions=1
```

## Limits

- External `commit`, `gate`, and `manifest` links cannot be opened outside
  `$STATE` and are recorded as `unverified: outside the grant`; compute their
  SHA-256 checksums before calling `ledger`.
- Stage sign-offs and proposal acceptance require a person to approve the
  request in a terminal with `oxidepm approvals approve`.
- Policy, not a wall for the same Linux user: locked rows and human-only verbs
  are designed to block AI actors on the agent socket, not another process
  running under the same UID.
