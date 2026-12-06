# Explainer reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Explainer README](../../explainer/README.md).

## Purpose

Explainer builds bounded structured evidence bundles from Sentinel items, gives
threshold-grounded local adapter advice (`advise`), computes deterministic
daily digests (`explain daily`), and can optionally ask a local loopback
chat-completions model for suggestions labelled `Model suggestion, unverified.`

## Grant

- **Host:** `read` level on `opted-in` apps (Explainer makes zero host calls and
  takes no actions on apps).
- **Events:** none.
- **Filesystem:** reads and writes `$STATE` only.
- **Network / spawn:** outbound network allowed (the adapter client restricts
  endpoints to loopback `127.0.0.0/8`, `::1`, or `localhost` on `/v1/...`);
  no program spawning (`fs_read`, `fs_write`, `spawn` must be enforced).

## Config keys (`<OXIDEPM_HOME>/adapters/state/explainer/config.toml`)

- `[provider]`: `enabled` (`false` by default), `kind` (`"chat-completions"`),
  `endpoint` (`"http://127.0.0.1:8091/v1/chat/completions"`), `model` (`"local"`),
  `timeout_secs` (30), `max_output_tokens` (400).
- `[budget]`: `daily_calls` (20), `daily_tokens` (100000),
  `per_item_cooldown_secs` (600).

## Verbs

Manifest verbs: `explain` (`status`, `bundle`, `bundles`, `run`, `item`, `for`,
`daily`, `wrong`, `list`, `show`, `verify`) and `advise` (`list-kb`, `--audit`,
`--sent`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/explainer.sha256")
oxidepm adapter import "$adapters_dir/explainer.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info explainer | jq -er '.fingerprint')
oxidepm adapter enable explainer --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info explainer | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done
oxidepm --json explain status | jq -r '.result.provider.enabled'
oxidepm --json explain bundle build --items '[]' | jq -r '.result.bundle_id | startswith("b-")'
oxidepm --json explain daily --items '[]' --since 24h | jq -r '.result.feedback.open'
oxidepm --json advise list-kb | jq -r '.result.rules | map(.adapter) | join(",")'
oxidepm --json explain verify | jq -r '.result.verified'
```

```expect
false
true
0
watch,notifier,exporter-prometheus
true
```

## Limits

- The model is off by default and supports loopback local servers only (no
  remote endpoints).
- The Linux kernel does not enforce the host list in the grant; endpoint
  validation, proxy bypass, and redirect refusal are enforced by the adapter.
- Model answers are always unverified suggestions, never proof, and cannot
  modify apps or trigger actions.
- Policy, not a wall for the same Linux user: the actor guard is designed to
  restrict model runs and advice to human actors, while OS user separation is
  needed to isolate processes under the same UID.
