# Artifacts reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Artifacts README](../../artifacts/README.md).

## Purpose

Artifacts tracks file SHA-256 manifests under bound local roots, maintains a
hash-chained protected-paths list, enforces retention rules with
approval-gated quarantine and byte-verified restore, and judges test run result
files against acceptance rules.

## Grant

- **Host:** `read` level on `opted-in` apps (used to request and consume
  approvals for prune apply and protected-rule removal).
- **Events:** none.
- **Filesystem:** reads and writes `$STATE` and the working directory `$CWD`
  where each command starts.
- **Network / spawn:** none (`network`, `fs_read`, `fs_write`, `spawn` must be enforced).

## Config keys and files

Artifacts stores roots and manifests in `$STATE/manifests/`, protected rules in
`$STATE/protected/protected.toml` and `history.jsonl`, and judgements in
`$STATE/judge/judgements.jsonl`. Judge runs accept a TOML rules file (`suite`,
`max_proof_class`, `results_file_required`, `results_newer_than_start`,
`max_failed`, `max_errors`, `min_total`, `no_drop_below_last_pass`,
`allow_drop_percent`, `no_survivors`, `required_manifest_entries`).

## Verbs

Manifest verb: `artifacts` (`root`, `add`, `list`, `show`, `verify`, `remove`,
`head`, `protect`, `retention`, `prune`, `quarantine`, `restore`, `judge`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/artifacts.sha256")
oxidepm adapter import "$adapters_dir/artifacts.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info artifacts | jq -er '.fingerprint')
oxidepm adapter enable artifacts --accept "$fp" >/dev/null

art="$(pwd -P)/art-ref"
mkdir -p "$art/keep"
printf 'artifact payload\n' > "$art/keep/data.txt"
printf 'PASS demo/one\n' > "$art/results.log"
cat > "$art/rules.toml" <<'EOF'
suite = "ref-check"
results_file_required = true
max_failed = 0
max_errors = 0
min_total = 1
no_drop_below_last_pass = true
max_proof_class = "container"
EOF
now_ms=$(( $(date +%s) * 1000 ))
jq -cn --argjson ts "$now_ms" '{
  schema:1, suite:"ref-check", started:($ts - 1000), finished:$ts,
  exit_code:0, tests:{total:1, passed:1, failed:0, errors:0, skipped:0},
  results_file:"results.log", survivors:0, proof_class:"container"
}' > "$art/run.json"

(
    cd "$art"
    oxidepm artifacts root add refroot >/dev/null
    oxidepm artifacts add --root refroot keep/data.txt >/dev/null
    oxidepm --json artifacts verify --root refroot | jq -r '.result.matched'
    oxidepm artifacts protect add "$art/keep" --reason "retain" >/dev/null
    oxidepm --json artifacts judge run.json --rules rules.toml | jq -r '.result.verdict'
)
```

```expect
1
pass
```

## Limits

- Quarantine renames files into `.oxidepm-quarantine` on the same local
  filesystem and does not free disk space until a person removes them by hand.
- The protected list is a policy for cooperating tools, not an OS wall; another
  process under the same Linux user can still modify files directly.
- The judge never upgrades machine proof classes to `player-seen` or
  `owner-seen`; results claiming human proof return `inconclusive`.
- Prune apply and protected-rule removal require interactive approval in a
  terminal with `oxidepm approvals approve`.
