#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

fail() {
    if [[ ! -s $PROOF_WORK/failure ]]; then
        printf '%s\n' "${1//$'\n'/ }" > "$PROOF_WORK/failure"
    fi
    exit 1
}

trap 'fail "line $LINENO: $BASH_COMMAND (exit $?)"' ERR
export HOME=$PROOF_WORK/home OXIDEPM_HOME=$PROOF_WORK/home TMPDIR=$PROOF_WORK/tmp
unset OXIDEPM_ACTOR OXIDEPM_SOCKET OXIDEPM_TEST_LANDLOCK_ABI
state=$OXIDEPM_HOME/adapters/state/guard
public=$state/status.v1.json
jobs=$state/jobs.jsonl
# Adapter commands run from a project directory outside the daemon home.
mkdir -p "$state" "$TMPDIR" "$PROOF_WORK/project"
cd "$PROOF_WORK/project"
daemon_pid=

cleanup() {
    if [[ -n $daemon_pid ]]; then
        kill -TERM "$daemon_pid" 2>/dev/null || :
        wait "$daemon_pid" || :
    fi
}
trap cleanup EXIT

milliseconds() {
    date -u +%s%3N
}

wait_for() {
    local timeout_ms=$1 label=$2 deadline
    shift 2
    deadline=$(($(milliseconds) + timeout_ms))
    before_deadline "$deadline" "$label" "$@"
}

before_deadline() {
    local deadline=$1 label=$2
    shift 2
    while (( $(milliseconds) < deadline )); do
        if "$@" && (( $(milliseconds) < deadline )); then
            return
        fi
        sleep 0.05
    done
    fail "timed out waiting for $label"
}

assert_json() {
    local description=$1 document=$2
    shift 2
    if ! jq -e "$@" <<< "$document" >/dev/null; then
        printf '%s\n' "$document" >&2
        fail "$description"
    fi
}

daemon_ready() {
    if ! kill -0 "$daemon_pid" 2>/dev/null; then
        fail 'daemon exited during startup'
    fi
    oxidepm --json status --daemon 2>/dev/null |
        jq -e 'has("adapters") and has("sandbox")' >/dev/null
}

start_daemon() {
    oxidepmd >> "$PROOF_WORK/daemon.log" 2>&1 </dev/null &
    daemon_pid=$!
    wait_for 15000 'the daemon to answer' daemon_ready
}

stop_daemon() {
    local signal=$1 status=0
    kill -s "$signal" "$daemon_pid"
    wait "$daemon_pid" || status=$?
    daemon_pid=
    case "$signal/$status" in
        TERM/0 | KILL/137) ;;
        *) fail "daemon exited $status after $signal" ;;
    esac
}

adapter_ready() {
    oxidepm --json adapter info guard 2>/dev/null |
        jq -e '.enabled and .state == "ready"' >/dev/null
}

enable_guard() {
    oxidepm adapter enable guard --accept "$fingerprint" </dev/null
    wait_for 10000 'Guard to become ready' adapter_ready
}

import_guard() {
    local bundle=${1:-/proof/guard.tar.gz} hash info
    hash=$(sha256sum "$bundle")
    oxidepm adapter import "$bundle" --sha256 "${hash%% *}" --allow-reserved-name </dev/null > grant.txt
    info=$(oxidepm --json adapter info guard)
    assert_json 'import must leave Guard disabled' "$info" '.name == "guard" and .enabled == false'
    fingerprint=$(jq -er '.fingerprint | select(type == "string" and length > 0)' <<< "$info")
}

install_guard() {
    import_guard "$@"
    enable_guard
}

guard_bundle() {
    local reads=$1 writes=$2
    mkdir "$PROOF_WORK/package"
    jq --argjson reads "$reads" --argjson writes "$writes" '
        .permissions.fs.read += $reads | .permissions.fs.write += $writes
    ' /proof/manifest.json > "$PROOF_WORK/package/manifest.json"
    tar -xzf /proof/guard.tar.gz -C "$PROOF_WORK/package" oxidepm-guard
    tar -czf "$PROOF_WORK/guard.tar.gz" -C "$PROOF_WORK/package" manifest.json oxidepm-guard
}

configure() {
    local min=$1 max=$2 throttle=${3:-$2}
    cat > "$state/config.toml" <<EOF
sample_interval_seconds = 1
hold_sync_interval_ms = 50
minimum_dwell_seconds = 1
release_spacing_seconds = 2

[slot_rules.build]
min_slots = $min
max_slots = $max
throttle_slots = $throttle
freeze_slots = $min

[gate]
tick_ms = 100
EOF
    cat >> "$state/config.toml"
}

guard_result() {
    local expected=$1 reply code=0
    shift
    reply=$(oxidepm --json guard "$@") || code=$?
    if [[ $code != "$expected" ]]; then
        printf '%s\n' "$reply" >&2
        fail "guard $*: expected exit $expected, got $code"
    fi
    jq -e --argjson code "$expected" 'select(.exit_code == $code) | .result' <<< "$reply"
}

acquire() {
    local code=$1 project=$2
    shift 2
    guard_result "$code" gate acquire --project "$project" --class build "$@"
}

public_matches() {
    jq -e "$@" "$public" >/dev/null 2>&1
}

app_status() {
    oxidepm --json status |
        jq -e --arg name "$1" '.apps[] | select(.name == $name)'
}

app_matches() {
    local name=$1
    shift
    app_status "$name" | jq -e "$@" >/dev/null
}

register_app() {
    local app=$1 tag=$2
    cat > "$app.toml" <<EOF
[[apps]]
name = "$app"
mode = "cmd"
binary = "/bin/sleep"
args = ["60"]
no_autorestart = true
tags = ["$tag"]

[apps.adapters.guard]
EOF
    start_app "$app"
    wait_for 5000 "$app to run" app_matches "$app" '.state == "running"'
    oxidepm stop "$app"
    wait_for 5000 "$app to stop" app_matches "$app" '.state == "stopped"'
}

start_app() {
    oxidepm start "$1.toml"
}

hold() {
    local tag=$1 reason=$2 seconds=$3
    guard_result 0 hold add "$tag" --reason "$reason" \
        --until "$(date -u -d "+$seconds seconds" +%Y-%m-%dT%H:%M:%SZ)" >/dev/null
}

is_running() {
    app_matches "$1" '.state == "running" and (.pid | type == "number") and .hold_reason == null'
}
