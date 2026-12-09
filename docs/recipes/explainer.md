# Explainer reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Explainer README](../../explainer/README.md).

## Purpose

Explainer builds bounded structured evidence bundles from Sentinel items, gives
threshold-grounded local adapter advice (`advise`), computes deterministic
daily digests (`explain daily`), and can optionally ask a local loopback
chat-completions model, or Anthropic's Claude API when you turn it on, for
suggestions labelled `Model suggestion, unverified.`

## Grant

- **Host:** `read` level on `opted-in` apps (Explainer makes zero host calls and
  takes no actions on apps).
- **Events:** none.
- **Filesystem:** reads and writes `$STATE` only.
- **Network / spawn:** outbound network allowed (the adapter client restricts
  the `chat-completions` kind to loopback `127.0.0.0/8`, `::1`, or `localhost`
  on `/v1/...`, and the `anthropic-messages` kind to `https://api.anthropic.com/v1/messages`);
  no program spawning (`fs_read`, `fs_write`, `spawn` must be enforced).
- **Environment:** `OXIDEPM_EXPLAINER_API_KEY` is passed from the daemon, for
  the remote provider only.

## Config keys (`<OXIDEPM_HOME>/adapters/state/explainer/config.toml`)

- `[provider]`: `enabled` (`false` by default), `kind` (`"chat-completions"`, or
  `"anthropic-messages"` for the remote provider),
  `endpoint` (`"http://127.0.0.1:8091/v1/chat/completions"`), `model` (`"local"`),
  `timeout_secs` (30), `max_output_tokens` (400), and for the remote provider
  `confirm_remote`, `price_in_micro_usd_per_mtok` and `price_out_micro_usd_per_mtok`
  (no defaults), and `effort` (`"low"`, `"medium"` or `"high"`; `"low"` by default).
- `[budget]`: `daily_calls` (20), `daily_tokens` (100000),
  `per_item_cooldown_secs` (600), `monthly_micro_usd` (5000000, remote calls only).

The remote model thinks before it answers, and that thinking counts against
`max_output_tokens`. The default `effort = "low"` keeps it short. If replies stop
with the output limit, raise `max_output_tokens`, up to 4000 for the remote
provider. A higher `effort` makes the model think longer, so raise
`max_output_tokens` along with it.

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

- The model is off by default. The only remote endpoint is Anthropic's Messages
  API, and only after you name it, type the host in `confirm_remote`, set both
  prices and start the daemon with `OXIDEPM_EXPLAINER_API_KEY`. Remote calls are
  capped per UTC month (`monthly_micro_usd`).
- The Linux kernel does not enforce the host list in the grant; endpoint
  validation, proxy bypass, and redirect refusal are enforced by the adapter.
- Model answers are always unverified suggestions, never proof, and cannot
  modify apps or trigger actions.
- Policy, not a wall for the same Linux user: the actor guard is designed to
  restrict model runs and advice to human actors, while OS user separation is
  needed to isolate processes under the same UID.
