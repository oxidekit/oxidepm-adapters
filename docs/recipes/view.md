# View dashboard panels reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[ui-web README](../../ui-web/README.md) and
[VIEW-API.md](../../ui-web/docs/VIEW-API.md).

## Purpose

The `ui-web` adapter serves the local OxidePM dashboard (`/`), authenticated
JSON APIs for lanes, machine metrics, agents, Sentinel items, owner questions,
roadmaps (`/api/roadmap`, `/api/roadmap/NAME`), and host presence
(`/api/presence`), plus live lifecycle updates over WebSocket (`/ws`).

## Grant

- **Host:** `lifecycle` level on `opted-in` apps.
- **Events:** `lifecycle`.
- **Filesystem:** reads and writes `$STATE` only (panels read files under
  `$STATE/sources/`).
- **Network / spawn:** listens on `127.0.0.1:9615` (`X-API-Key` required on all
  data routes; `Host` checked on every route; `X-OXD-Confirm` required on
  writes); no program spawning.

## Config keys (`<OXIDEPM_HOME>/adapters/state/ui-web/config.toml`)

- Top level: `listen` (`"127.0.0.1:9615"`), `key` (generated on first start),
  `origin` (optional CORS origin), `allowed_hosts` (optional proxy host list),
  `controls` (`false` by default; enables opt-in `stop-tree` and `requeue`).
- Thresholds: `[lanes]` (`stuck_after_secs`, `stale_after_secs`),
  `[sources.machine|agents|items|questions|roadmap|presence]` (`stale_after_secs`).

## Verbs

Manifest verb: `web` (`oxidepm web [status]`, `oxidepm web new-key`,
`oxidepm web lanes`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
state_root="${OXIDEPM_HOME:?Set OXIDEPM_HOME}/adapters/state"
digest=$(cat "$adapters_dir/ui-web.sha256")
oxidepm adapter import "$adapters_dir/ui-web.tar.gz" --sha256 "$digest" --allow-reserved-name >/dev/null
mkdir -p "$state_root/ui-web"
cat > "$state_root/ui-web/config.toml" <<'EOF'
listen = "127.0.0.1:9615"
key = "view-ref-key-0123456789-abcdefgh"
controls = false
EOF
fp=$(oxidepm --json adapter info ui-web | jq -er '.fingerprint')
oxidepm adapter enable ui-web --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info ui-web | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done
oxidepm --json web lanes | jq -r '.result.schema'
python3 - <<'PY'
import http.client, json
conn = http.client.HTTPConnection("127.0.0.1", 9615, timeout=10)
headers = {"X-API-Key": "view-ref-key-0123456789-abcdefgh"}
conn.request("GET", "/api/roadmap", headers=headers)
r1 = json.loads(conn.getresponse().read())
conn.request("GET", "/api/presence", headers=headers)
r2 = json.loads(conn.getresponse().read())
conn.close()
print(f"roadmap={r1['status']} presence={r2['status']}")
PY
```

```expect
1
roadmap=unavailable presence=unavailable
```

## Limits

- No TLS is built in; keep `listen` on loopback or place a TLS reverse proxy in
  front and list its host name in `allowed_hosts`.
- Controls are disabled by default and expose opt-in `stop-tree` and `requeue`
  only; launch holds are managed in the CLI, Guard, or Sentinel.
- Core approvals cannot be decided from the web page; approval questions show
  the `oxidepm approvals approve` command to run in a terminal.
- Missing panel source files return `{"status":"unavailable"}` rather than an
  error; source files must be regular, owner-only (`0600`), and schema-valid.
