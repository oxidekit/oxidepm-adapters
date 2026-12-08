# Relay reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Relay README](../../relay/README.md).

## Purpose

`relay` provides approval-gated, paste-only delivery of sanitized single-line
messages into a configured `tmux` pane inside bracketed-paste markers with an
untrusted-source label. Enter is not sent in this release.

## Grant

- **Host:** `read` level on `opted-in` apps.
- **Events:** none.
- **Env / sockets:** passes and connects only to `OXIDEPM_RELAY_TMUX_SOCKET`
  (must be set in `oxidepmd`'s environment before starting the daemon, pointing
  to an absolute socket path outside `OXIDEPM_HOME`).
- **Filesystem:** reads and writes `$STATE` only (no `/proc` access).
- **Network:** none.
- **Spawn:** named allowlist (`tmux` only; requires `tmux` with
  `paste-buffer -S` and Landlock ABI 9 or later). Requires enforcement of
  `network`, `fs_read`, `fs_write`, and `spawn`.

## Config (`<OXIDEPM_HOME>/adapters/state/relay/config.toml`)

- `expected`: non-empty list of `{ exe = "/abs/path", argv_contains = "..." }`.
- `peers`: allowed peer labels (`["teammate"]`).
- `max_bytes`: UTF-8 input cap (default `4096`, max `8192`).

## Verbs

Manifest verb: `relay` (`oxidepm relay request --target %N --peer LABEL (--text TEXT | --file NAME) | send ID | inbox [show ID] | accept ID | status | cancel ID | outbox`).
`inbox` and `accept` are how a person handles
[requests filed by agents](../../relay/README.md#agent-requests).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
digest=$(cat "$adapters_dir/relay.sha256")
oxidepm adapter import "$adapters_dir/relay.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info relay | jq -er '.fingerprint')
oxidepm adapter enable relay --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info relay | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

state="$OXIDEPM_HOME/adapters/state/relay"
mkdir -p "$state/outbox"
chmod 0700 "$state" "$state/outbox"
dd_bin=$(realpath /usr/bin/dd)
cat > "$state/config.toml" <<EOF
expected = [{ exe = "$dd_bin", argv_contains = "status=none" }]
peers = ["teammate"]
max_bytes = 256
EOF
chmod 0600 "$state/config.toml"
printf 'queued note\n' > "$state/outbox/note.txt"
chmod 0600 "$state/outbox/note.txt"

oxidepm --json relay outbox | jq -r '.result.files[0].name'
req1=$(oxidepm --json relay request --target "${RELAY_PANE:?Set RELAY_PANE}" --peer teammate --text "hello pane" | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $req1" /dev/null >/dev/null
oxidepm --json relay send "$req1" >/dev/null
req2=$(oxidepm --json relay request --target "$RELAY_PANE" --peer teammate --file note | jq -er '.result.id')
oxidepm --json relay status | jq -r '.result.pending | length'
oxidepm --json relay cancel "$req2" >/dev/null
oxidepm --json relay status | jq -r '.result.pending | length'
```

```expect
note.txt
1
0
```

## Limits

- Policy with an audit trail, not a wall for the same Linux user: any process
  running as your user can call `tmux send-keys` directly.
- Paste-only (never presses Enter); foreground hints cannot guarantee the
  target prompt state in the final milliseconds before paste.
