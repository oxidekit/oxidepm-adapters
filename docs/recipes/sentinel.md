# Sentinel reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Sentinel README](../../sentinel/README.md).

## Purpose

Sentinel monitors opted-in OxidePM apps and host metrics, tracks state deltas
(`NEW`, `WORSENING`, `RESOLVED`) in a local would-publish ledger, enforces a
configurable login-loop circuit breaker, watches for canary leaks, and checks
Secret Service lock state without handling passwords.

## Grant

- **Host:** `lifecycle` level on `opted-in` apps, with `admission` for holds.
- **Events:** `lifecycle`, `log` (requires explicit consent and per-app
  `log_stream = true`), and `approval`.
- **Filesystem:** reads `$STATE`, `/proc/loadavg`, `/proc/meminfo`; writes `$STATE`.
- **Network / spawn:** none (`network`, `fs_read`, `fs_write`, `spawn` must be enforced).
- **Socket pass-through:** optional `OXIDEPM_SESSION_BUS` for read-only keyring checks.

## Config keys (`<OXIDEPM_HOME>/adapters/state/sentinel/config.toml`)

- Top level: `poll_interval_secs` (60), `debounce_ms` (5000), `rate_limit_secs`
  (300), `value_step` (1), `wrong_suppress_secs` (86400), `wrong_lowers_severity` (true).
- Rules: `[rules.<name>]` (`crash_loop`, `stuck`, `tree_cpu`, `tree_ram`,
  `memory_limit_near`, `unhealthy`, `held`, `stale_heartbeat`, `load`, `swap`,
  `disk`, `keyring`), `[rules.keyring.unlock_hook]`.
- Logs & breaker: `[[log_rules]]`, `[log_pack.*]`, `[login_breaker]`.
- Outputs: `[outputs]` (`spool_keep`, `spool_rate_per_kind_per_min`, `bar_top_items`).

## Verbs

Manifest verb: `sentinel` (`oxidepm sentinel status|items|sent|stats|bar|resolve|wrong|attach|canary`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/sentinel.sha256")
oxidepm adapter import "$adapters_dir/sentinel.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info sentinel | jq -er '.fingerprint')
oxidepm adapter enable sentinel --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info sentinel | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done
for _ in $(seq 1 30); do
    if oxidepm --json sentinel status 2>/dev/null | jq -e '.result.source == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done
oxidepm --json sentinel status | jq -r '.result | "source=\(.source) open=\(.open_items)"'
oxidepm sentinel bar | jq -r '.class'
oxidepm --json sentinel canary new demo-check | jq -r '.result.name'
oxidepm --json sentinel canary list | jq -r '.result | length'
oxidepm --json sentinel canary remove demo-check | jq -r '.result.name'
```

```expect
source=ready open=0
ok
demo-check
1
demo-check
```

## Limits

- Sentinel records alerts locally; delivery to external channels requires a
  separate Notifier grant on `alerts/`.
- Keyring health never reads, stores, prompts for, or types a password; unlock
  hooks run only in a person's helper terminal after `oxidepm approvals approve`.
- Live log delivery is best effort and ignores lines over 1,024 UTF-8 bytes.
- Policy, not a wall for the same Linux user: a process under the same UID can
  access `$STATE` and the main socket directly.
