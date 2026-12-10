# Run an agent fleet safely

OxidePM runs on Linux (x86_64 and aarch64). This walkthrough shows how to pair
five adapters (`sentinel`, `explainer`, `ledger`, `artifacts`, and `ui-web`)
with one running daemon to supervise local worker lanes, record evidence, and
keep destructive or interactive actions behind human confirmation.

## What you get

- **Alerts only on new or worse things:** Sentinel tracks open items by rule
  and subject and records transitions (`NEW`, `WORSENING`, `RESOLVED`) instead
  of repeating identical warnings on every poll.
- **Holds on login loops:** When an opted-in lane repeats authentication or
  URL-open prompts, Sentinel sets a timed launch hold and stops only that app's
  process group.
- **A roadmap with evidence:** Ledger keeps rows, decisions, and stage sign-offs
  in a hash-chained journal where step changes require a new evidence link.
- **Suggestions you can ignore:** Explainer builds structured evidence bundles
  without raw log lines and, when you explicitly turn on a model (a local one,
  or Anthropic's Claude API), labels every answer `Model suggestion, unverified.`
  with zero ability to act on apps.
- **Protected artifacts and reversible pruning:** Artifacts hashes files in a
  manifest, blocks protected paths from prune plans, requires a terminal
  approval to apply a plan, and moves files into `.oxidepm-quarantine` for
  byte-verified restore.

## Install and enable the adapters

Each adapter runs under its own sandbox profile and permission grant. Review
every grant with `oxidepm adapter info <name>` and accept its exact fingerprint
with `oxidepm adapter enable <name> --accept FINGERPRINT`:

| Adapter | What the grant allows in plain words |
| --- | --- |
| `sentinel` | Lifecycle, live log, approval, and admission access for opted-in apps (explicit consent required); reads `$STATE`, `/proc/loadavg`, and `/proc/meminfo`; writes `$STATE`; no network and no program spawning. |
| `explainer` | Read-only host access for opted-in apps (makes zero host calls); reads and writes `$STATE`; outbound network allowed so the adapter can reach the configured model endpoint: a loopback one, or `api.anthropic.com` when you turn on the remote provider (the model is off by default); receives `OXIDEPM_EXPLAINER_API_KEY` from the daemon; no program spawning. |
| `ledger` | Read-only host access for opted-in apps (used for status feeders and approval consumption); reads and writes only its own `$STATE` directory; no network and no program spawning. |
| `artifacts` | Read-only host access for opted-in apps (used for approvals); reads and writes `$STATE` and the working directory `$CWD` you run it from; no network and no program spawning. |
| `ui-web` | Lifecycle host access for opted-in apps and lifecycle events; reads and writes `$STATE`; listens on `127.0.0.1:9615` behind `X-API-Key` and `Host` guards; dashboard controls start disabled (`controls = false`). |

Set `OXIDEPM_HOME` to a fresh directory, start `oxidepmd` with that home, and
point `ADAPTERS_DIR` at your locally built `.tar.gz` adapter archives and
`.sha256` checksum files (see the
[adapter README](../../README.md#try-a-preview-adapter-from-source) for
packaging from source). Run the blocks below in order in one shell outside
`OXIDEPM_HOME`.

```sh test
state_root="${OXIDEPM_HOME:?Set OXIDEPM_HOME}/adapters/state"
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
work="$(pwd -P)/fleet-demo"
mkdir -p "$work"

for name in sentinel explainer ledger artifacts ui-web; do
    digest=$(cat "$adapters_dir/$name.sha256")
    extra=()
    if [ "$name" = "ui-web" ]; then
        extra=(--allow-reserved-name)
    fi
    oxidepm adapter import "$adapters_dir/$name.tar.gz" --sha256 "$digest" "${extra[@]}" >/dev/null
    oxidepm adapter info "$name" >/dev/null
done

mkdir -p "$state_root/sentinel" "$state_root/ui-web"
cat > "$state_root/sentinel/config.toml" <<EOF
poll_interval_secs = 1
debounce_ms = 0
rate_limit_secs = 0

[login_breaker]
apps = ["alpha", "beta", "gamma"]
count = 3
window_minutes = 1
hold_secs = 120

[rules.disk]
threshold = 999999999

[rules.disk.mounts."$work"]
EOF

cat > "$state_root/ui-web/config.toml" <<'EOF'
listen = "127.0.0.1:9615"
key = "fleet-demo-key-0123456789-abcdef"
controls = false
EOF

for name in sentinel explainer ledger artifacts ui-web; do
    fp=$(oxidepm --json adapter info "$name" | jq -er '.fingerprint')
    oxidepm adapter enable "$name" --accept "$fp" >/dev/null
done

for name in sentinel explainer ledger ui-web; do
    for _ in $(seq 1 30); do
        if oxidepm --json adapter info "$name" | jq -e '.enabled and .state == "ready"' >/dev/null; then
            break
        fi
        sleep 0.2
    done
done
echo "adapters ready"
```

```expect
adapters ready
```

## Worked example

### 1. Start three lanes

Define three lanes (`alpha`, `beta`, `gamma`) in `oxidepm.config.toml`. Each
lane opts into Sentinel live logs (`log_stream = true`) and `ui-web`. Lane
`alpha` waits for a trigger file before printing authentication prompts; `beta`
and `gamma` stay quiet.

```sh test
cat > "$work/alpha.sh" <<'EOF'
#!/bin/sh
printf '%s\n' 'alpha started'
while [ ! -f trigger-login ]; do sleep 0.1; done
printf '%s\n' \
    'Waiting for authentication' \
    'Waiting for authentication' \
    'Open this URL: https://example.invalid/login'
exec sleep 120
EOF

cat > "$work/idle.sh" <<'EOF'
#!/bin/sh
exec sleep 120
EOF

chmod +x "$work/alpha.sh" "$work/idle.sh"

cat > "$work/oxidepm.config.toml" <<EOF
[[apps]]
name = "alpha"
binary = "./alpha.sh"
cwd = "$work"
restart = "never"

[apps.adapters.sentinel]
log_stream = true

[apps.adapters.ui-web]

[[apps]]
name = "beta"
binary = "./idle.sh"
cwd = "$work"
restart = "never"

[apps.adapters.sentinel]
log_stream = true

[apps.adapters.ui-web]

[[apps]]
name = "gamma"
binary = "./idle.sh"
cwd = "$work"
restart = "never"

[apps.adapters.sentinel]
log_stream = true

[apps.adapters.ui-web]
EOF

oxidepm start "$work/oxidepm.config.toml" >/dev/null
for _ in $(seq 1 30); do
    running=$(oxidepm status --json | jq '[.apps[] | select(.state == "running")] | length')
    if [ "$running" = "3" ]; then
        break
    fi
    sleep 0.2
done
oxidepm status --json | jq -r '.apps | sort_by(.name)[] | "\(.name): \(.state)"'
```

```expect
alpha: running
beta: running
gamma: running
```

### 2. Trip the login-loop breaker on one lane

When `alpha` prints three authentication/login lines within one minute,
Sentinel places a timed hold on `alpha` and stops only `alpha`'s process group.
`beta` and `gamma` keep running untouched.

```sh test
for _ in $(seq 1 30); do
    if oxidepm --json sentinel status | jq -e '.result.source == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

touch "$work/trigger-login"
for _ in $(seq 1 50); do
    state=$(oxidepm status --json | jq -r '.apps[] | select(.name == "alpha") | .state')
    if [ "$state" = "stopped" ]; then
        break
    fi
    sleep 0.2
done
oxidepm status --json | jq -r '.apps | sort_by(.name)[] | "\(.name): \(.state) hold=\(.hold_reason // "none")"'
```

```expect
alpha: stopped hold=Sentinel login circuit breaker
beta: running hold=none
gamma: running hold=none
```

### 3. Check the disk floor alert

Sentinel's `[rules.disk]` checks available space on configured local mount
paths and raises a `disk` item when free space drops below the configured MiB
threshold. Here the demo set an intentionally high threshold so the alert fires
immediately.

```sh test
for _ in $(seq 1 30); do
    if oxidepm --json sentinel items | jq -e '.result | any(.kind == "disk")' >/dev/null; then
        break
    fi
    sleep 0.2
done
oxidepm --json sentinel items | jq -r '.result[] | select(.kind == "disk") | "\(.kind): \(.severity)"'
```

```expect
disk: ...
```

### 4. Answer an owner question in the dashboard API

Choice questions written to `<OXIDEPM_HOME>/adapters/state/ui-web/sources/questions.jsonl`
are shown in the web dashboard and answered through `POST /api/questions/<id>/answer`.
Every answer requires both the `X-API-Key` header and a single-use `X-OXD-Confirm`
token fetched from `POST /api/confirm`. Without the confirmation token the
adapter returns HTTP 403.

```sh test
sources="$state_root/ui-web/sources"
mkdir -p "$sources"
chmod 0700 "$sources"
now_iso=$(date -u +%Y-%m-%dT%H:%M:%SZ)
printf '{"id":"ship-mode","kind":"choice","text":"Which profile?","options":["debug","release"],"recommended_default":"release","timeout_secs":300,"asked_by":"fleet","asked_at":"%s"}\n' "$now_iso" > "$sources/questions.jsonl"
chmod 0600 "$sources/questions.jsonl"

python3 - <<'PY'
import http.client, json

KEY = "fleet-demo-key-0123456789-abcdef"

def req(method, path, body=None, token=None):
    headers = {"X-API-Key": KEY}
    if token is not None:
        headers["X-OXD-Confirm"] = token
    if body is not None:
        headers["Content-Type"] = "application/json"
    conn = http.client.HTTPConnection("127.0.0.1", 9615, timeout=10)
    conn.request(method, path, None if body is None else json.dumps(body), headers)
    resp = conn.getresponse()
    data = resp.read()
    conn.close()
    return resp.status, json.loads(data)

s1, _ = req("POST", "/api/questions/ship-mode/answer", {"answer": "release"})
assert s1 == 403, s1
s2, conf = req("POST", "/api/confirm")
assert s2 == 200, s2
s3, ans = req("POST", "/api/questions/ship-mode/answer", {"answer": "release"}, token=conf["confirm"])
assert s3 == 200, s3
print(f"unconfirmed={s1} confirmed={s3} actor={ans['data']['answered_by']}")
PY
```

```expect
unconfirmed=403 confirmed=200 actor=human:web
```

### 5. Move a ledger row with evidence

Ledger refuses any step or completion change that lacks a new structured
evidence link. Adding a checksummed gate link lets the move proceed and keeps
the hash-chained history verifiable.

```sh test
now_ms=$(( $(date +%s) * 1000 ))
sha_init=$(printf 'init-check' | sha256sum | awk '{print $1}')
sha_pass=$(printf 'gate-pass' | sha256sum | awk '{print $1}')

row=$(jq -cn --argjson ts "$now_ms" --arg sha "$sha_init" '{
  id: "packaging",
  title: "Build release packages",
  group: "Release",
  stage: "Build",
  weight: 4,
  steps: 4,
  state: "running",
  detail_public: "Linux x86_64 binaries built",
  detail_private: "internal-note-do-not-export",
  locked: false,
  updated_by: "operator",
  updated_at: $ts,
  depends_on: [],
  evidence: [{kind: "gate", ref: "init.json", checksum: $sha}],
  feeder: null,
  last_moved: $ts
}')
oxidepm ledger add release "$row" >/dev/null

no_ev=$(printf '%s\n' "$row" | jq -c '.steps = 8')
if oxidepm ledger set release "$no_ev" >/dev/null 2>&1; then
    echo "unexpected-accept"
else
    echo "evidence-less move refused"
fi

with_ev=$(printf '%s\n' "$row" | jq -c --arg sha "$sha_pass" '.steps = 8 | .evidence += [{kind: "gate", ref: "pass.json", checksum: $sha}]')
oxidepm ledger set release "$with_ev" >/dev/null
oxidepm --json ledger show release | jq -r '.result | "percent=\(.percent) steps=\(.rows[0].steps)"'
oxidepm --json ledger verify release | jq -r '.result | "verified=\(.verified) records=\(.records)"'
```

```expect
evidence-less move refused
percent=80 steps=8
verified=true records=2
```

### 6. Export the roadmap and Sentinel feeds for the status bar

Both Ledger and Sentinel emit single-line JSON documents tailored for status
bar command widgets. Public Ledger exports omit `detail_private`.

```sh test
bar=$(oxidepm ledger export release --format bar)
printf '%s\n' "$bar" | jq -r '"ledger_bar=\(.text) class=\(.class) pct=\(.percentage)"'
if printf '%s\n' "$bar" | grep -q 'internal-note-do-not-export'; then
    echo "private-leaked"
else
    echo "private-omitted"
fi
oxidepm sentinel bar | jq -r '"sentinel_bar_class=\(.class) open=\(.unresolved)"'
```

```expect
ledger_bar=release 80% class=ok pct=80
private-omitted
sentinel_bar_class=...
```

### 7. Generate a morning report

`oxidepm ledger report` summarizes road progress, row movements, stage closes,
decisions, and stale rows over a configurable window (`1h` through `30d`)
without calling any model.

```sh test
oxidepm ledger report release --since 24h | head -n 1
oxidepm --json ledger report release --since 24h --format json | jq -r '.result | "moved=\(.moved_rows.items | length) now=\(.road.percent_now)"'
```

```expect
# Ledger report
moved=2 now=80
```

### 8. Plan, approve, apply, and restore an artifact prune

Artifacts hashes files under a bound root, excludes protected paths from prune
plans, requires a terminal approval before moving files into
`.oxidepm-quarantine`, and restores quarantined bytes cleanly.

```sh test
art_root="$work/artifacts-root"
mkdir -p "$art_root/keep" "$art_root/scratch"
printf 'evidence bytes\n' > "$art_root/keep/report.txt"
printf 'old log bytes\n' > "$art_root/scratch/old.log"

(
    cd "$art_root"
    oxidepm artifacts root add demo >/dev/null
    oxidepm artifacts add --root demo keep/report.txt scratch/old.log --class logs >/dev/null
    oxidepm artifacts protect add "$art_root/keep" --reason "keep evidence" >/dev/null
    oxidepm artifacts retention set logs --min-age-days 1 --root demo >/dev/null
)

# Age the fixture manifest so the 1-day retention rule selects scratch/old.log.
python3 - "$state_root/artifacts/manifests/demo" <<'PY'
import hashlib, json, pathlib, sys
d = pathlib.Path(sys.argv[1])
journal = d / "manifest.jsonl"
out, prev, count = [], None, 0
for line in journal.read_text().splitlines():
    entry = line[len('{"entry":'):line.rfind(',"sha256":')]
    val = json.loads(entry)
    entry = entry.replace(f'"created":{val["row"]["created"]}', '"created":0', 1)
    entry = entry.replace(f'"previous_sha256":{json.dumps(val["previous_sha256"])}', f'"previous_sha256":{json.dumps(prev)}', 1)
    sha = hashlib.sha256(entry.encode()).hexdigest()
    rec = f'{{"entry":{entry},"sha256":"{sha}"}}\n'
    prev = hashlib.sha256(rec.encode()).hexdigest()
    out.append(rec)
    count += 1
journal.write_text("".join(out))
(d / "manifest.head").write_text(json.dumps({"records": count, "sha256": prev}))
PY

(
    cd "$art_root"
    plan_json=$(oxidepm --json artifacts prune plan --root demo)
    plan_id=$(printf '%s\n' "$plan_json" | jq -er '.result.plan_id')
    printf '%s\n' "$plan_json" | jq -r '.result.entries | map(.path) | join(",")'
    approval_id=$(oxidepm --json artifacts prune request "$plan_id" --root demo | jq -er '.result.approval.id')
    printf 'approve\n' | script -qec "oxidepm approvals approve $approval_id" /dev/null >/dev/null
    oxidepm --json artifacts prune apply "$plan_id" "$approval_id" --root demo | jq -r '.result | "moved=\(.moved)"'
    oxidepm --json artifacts restore "$plan_id" scratch/old.log --root demo | jq -r '.result | "restored=\(.restored)"'
    cat scratch/old.log
)
```

```expect
scratch/old.log
moved=1
restored=1
old log bytes
```

## Omarchy bar widgets

Add command widgets to a `bar.layout` array in `~/.config/omarchy/shell.json`.
The Ledger widget runs `oxidepm ledger export NAME --format bar`; the Sentinel
widget reads `feed.json` directly so the bar avoids a daemon round trip on
every tick.

```json
[
  {
    "id": "ledger",
    "type": "command",
    "exec": "oxidepm ledger export release --format bar",
    "interval": 60
  },
  {
    "id": "sentinel",
    "type": "command",
    "exec": "cat \"${OXIDEPM_HOME:-$HOME/.oxidepm}/adapters/state/sentinel/feed.json\" 2>/dev/null",
    "interval": 5
  }
]
```

## Local-model quick start

Explainer starts with the model off. To enable optional explanations on a
loopback chat-completions server such as `llama-server`, start the server on
`127.0.0.1:8091`, edit `<OXIDEPM_HOME>/adapters/state/explainer/config.toml` to
set `enabled = true` under `[provider]`, and inspect the result with `explain`.

```sh notest
# notest: requires a local model server binary such as llama-server
llama-server -m /path/to/model.gguf --host 127.0.0.1 --port 8091
```

```toml
# <OXIDEPM_HOME>/adapters/state/explainer/config.toml
[provider]
enabled = true
endpoint = "http://127.0.0.1:8091/v1/chat/completions"
model = "local"

[budget]
daily_calls = 20
daily_tokens = 100000
```

```sh notest
# notest: requires a running local model server when provider.enabled is true
oxidepm explain status
items=$(oxidepm sentinel items --json | jq -c '.result')
oxidepm explain daily --items "$items" --since 24h
```

## Limits to keep in mind

- **Linux only:** OxidePM runs on Linux (x86_64 and aarch64). Sandbox
  enforcement requires Landlock and seccomp on the Linux kernel.
- **Suggestions are never proof:** Explainer output is always labelled
  `Model suggestion, unverified.` It reads structured evidence bundles only and
  holds no grant to act on apps. Treat every answer as a hint for a person to
  verify.
- **Adapter-enforced endpoint list:** by default Explainer restricts
  connections to a loopback URL in its own client. The
  [remote provider](../../explainer/README.md#remote-provider) is off by
  default. To turn it on you set `kind = "anthropic-messages"`, its endpoint, a
  model and both prices, type `api.anthropic.com` into `confirm_remote` as your
  consent, and start the daemon with the key in `OXIDEPM_EXPLAINER_API_KEY`,
  the only place the key is read from. Explainer then sends evidence bundles to
  `api.anthropic.com` over HTTPS and to no other remote host. Remote spending is
  capped per UTC month, 5 USD by default and 50 USD at most, counted from the
  prices you enter. Redirects are refused and proxy settings ignored. The Linux
  kernel does not enforce the host list in the grant.
- **Keyring health never touches passwords:** Sentinel checks only the Secret
  Service `Locked` property over read-only D-Bus calls. It never reads, stores,
  prompts for, or types a password; a person enters any password directly in
  their own terminal helper.
- **Policy, not a wall for the same Linux user:** The daemon's actor policy is
  designed to keep AI callers on the agent socket away from operator verbs,
  locked ledger rows, protected apps, and approval decisions. However, any
  process running under the same Linux user as `oxidepmd` can still access the
  same files and the main socket through ordinary OS permissions. For strong
  isolation, run untrusted agents as a separate Linux user or inside a
  container.
- **Approvals happen in a terminal:** Approving a stage sign-off, a prune plan,
  a protected-rule removal, or a keyring unlock hook is a decision a person
  makes in an interactive terminal with `oxidepm approvals approve`.
- **Quarantine does not free disk space:** `oxidepm artifacts prune apply`
  moves files into `.oxidepm-quarantine` on the same filesystem so `restore`
  can bring them back. Disk space is reclaimed only when a person removes the
  quarantined files by hand.
- **Dashboard controls scope:** `ui-web` controls are off by default and cover
  opt-in `stop-tree` and `requeue` actions only; holds are managed through the
  CLI, Guard, or Sentinel.

## Reference pages

- [Sentinel reference](sentinel.md)
- [Explainer reference](explainer.md)
- [Ledger reference](ledger.md)
- [Artifacts reference](artifacts.md)
- [View dashboard panels reference](view.md)
