#!/usr/bin/env bash
set -euo pipefail

recipe=false
if [[ ${1:-} == --recipe ]]; then
    recipe=true
    shift
fi
if [[ $# != 1 ]]; then
    echo "Usage: $0 [--recipe] <private-results-directory>" >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-guard}
if ! (LC_ALL=C; [[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]); then
    echo 'OXIDEPM_DOCKER_LANE must start with a lowercase letter or digit and contain only lowercase letters, digits, and hyphens.' >&2
    exit 2
fi

read -r _ load_5m _ < /proc/loadavg
if awk -v average="$load_5m" 'BEGIN { exit !(average > 30) }'; then
    echo "Guard proof deferred: five-minute load is $load_5m (limit 30)." >&2
    exit 75
fi
if ! systemctl --user is-active --quiet mei-mem-guard &&
    ! systemctl is-active --quiet mei-mem-guard; then
    echo "Guard proof deferred: mei-mem-guard is not running." >&2
    exit 75
fi

root=$(cd -- "$(dirname -- "$0")/.." && pwd)
core=$(cd -- "$root/../oxidepm" && pwd)
if [[ -n ${OXIDEPM_GUARD_RELEASE_TARGET_DIR:-} ]]; then
    core_target=$OXIDEPM_GUARD_RELEASE_TARGET_DIR
    adapter_target=$OXIDEPM_GUARD_RELEASE_TARGET_DIR/adapters
else
    core_target=${OXIDEPM_CORE_TARGET_DIR:?Set OXIDEPM_CORE_TARGET_DIR}/guard-proof
    adapter_target=${CARGO_TARGET_DIR:?Set CARGO_TARGET_DIR}/guard-proof
fi

umask 077
mkdir -p -- "$1" "$core_target" "$adapter_target"
core_target=$(cd -- "$core_target" && pwd)
adapter_target=$(cd -- "$adapter_target" && pwd)
work=$(mktemp -d "$(cd -- "$1" && pwd)/guard-proof.XXXXXXXX")
context=
scenarios=(install floors holds gate-fairness gate-retry yield restart usage override status-file
    ledger-btrfs space-btrfs clean-btrfs sudoers negative-ai negative-protected negative-crash negative-grant)

suffix=${work##*.}
image=oxidepm-guard-proof:run-$suffix
sudoers_image=oxidepm-guard-proof:sudoers-$suffix
container_name=oxd-$lane-$suffix
image_build_started=false
container_id=
export CARGO_BUILD_JOBS=8

cleanup() {
    if [[ -n $container_id ]]; then
        # Give the fixture time to unmount and detach its devices.
        docker stop --time 30 "$container_id" >/dev/null
        docker rm "$container_id" >/dev/null
    fi
    if [[ -n $context ]]; then
        rm -rf -- "$context"
    fi
    if ! "$image_build_started"; then
        return 0
    fi
    local tag owner
    for tag in "$sudoers_image" "$image"; do
        owner=$(docker image inspect --format '{{index .Config.Labels "org.oxidepm.guard-proof.run"}}' \
            "$tag" 2>/dev/null) || continue
        if [[ $owner == "$container_name" ]]; then
            docker image rm "$tag" >/dev/null
        fi
    done
}

prepare_context() {
    context=$(mktemp -d "$adapter_target/guard-context.XXXXXXXX") || return
    mkdir -p "$context/bin" "$context/proof" "$context/package" || return
    echo 'Building core release binaries'
    (
        cd "$core" &&
        CARGO_TARGET_DIR="$core_target" cargo build --locked --offline --release \
            -p oxidepm -p oxidepmd -p oxidepm-sandbox
    ) > "$work/core-build.log" 2>&1 || {
        echo "Core release build failed. See $work/core-build.log." >&2
        return 1
    }
    local tests=(--test schema)
    if ! "$recipe"; then
        tests+=(--test sudoers_lint)
    fi
    echo 'Building Guard and the proof checks'
    (
        cd "$root" &&
        CARGO_TARGET_DIR="$adapter_target" cargo test --locked --offline --release \
            -p oxidepm-adapter-guard "${tests[@]}" --no-run --message-format=json
    ) > "$work/guard-build.jsonl" 2> "$work/guard-build.log" || {
        echo "Guard release build failed. See $work/guard-build.log and $work/guard-build.jsonl." >&2
        return 1
    }
    local checker
    checker=$(jq -ers '[.[] | select(.reason == "compiler-artifact" and
        .target.name == "schema" and .profile.test and .executable != null)]
        | if length == 1 then .[0].executable else error("expected one schema test binary") end' \
        "$work/guard-build.jsonl") || return
    install -m 0755 -t "$context/bin" "$core_target/release/"{oxidepm,oxidepmd,oxidepm-sandbox} \
        "$root/guard/tools/guard-run" || return
    install -m 0755 "$checker" "$context/bin/guard-status-schema-test" || return
    if ! "$recipe"; then
        checker=$(jq -ers '[.[] | select(.reason == "compiler-artifact" and
            .target.name == "sudoers_lint" and .profile.test and .executable != null)]
            | if length == 1 then .[0].executable else error("expected one sudoers test binary") end' \
            "$work/guard-build.jsonl") || return
        install -m 0755 "$checker" "$context/bin/guard-sudoers-lint-test" || return
        install -m 0755 "$root/guard/tools/guard-btrfs-chunks" "$context/bin/" || return
        install -m 0644 "$root/guard/tests/container/sudoers-btrfs.sh" "$context/proof/" || return
    fi
    install -m 0755 "$adapter_target/release/oxidepm-guard" "$context/package/oxidepm-guard" || return
    install -m 0644 "$root/guard/manifest.json" "$context/package/manifest.json" || return
    tar -czf "$context/proof/guard.tar.gz" -C "$context/package" manifest.json oxidepm-guard || return
    rm -r -- "$context/package" || return
    install -m 0644 -t "$context/proof" "$root/guard/presets/unreal-conflict.retry" \
        "$root/guard/manifest.json" \
        "$root/guard/tests/container/"{run-scenarios.sh,common.sh,btrfs.sh,cleanup-checks.sh} || return
    cp -R -- "$root/guard/tests/container/scenarios" "$context/proof/scenarios" || return
    chmod -R a+rX "$context"
}

build_image() {
    local base=${GUARD_PROOF_BASE_IMAGE:-ubuntu:26.04}
    local tag
    for tag in "$image" "$sudoers_image"; do
        if docker image inspect "$tag" >/dev/null 2>&1; then
            echo "Image $tag already exists. Start a new proof run." >&2
            return 1
        fi
    done
    if ! docker image inspect "$base" >/dev/null 2>&1; then
        docker pull --platform linux/amd64 "$base" || return
    fi
    # The label gives this run its own image ID, even on a build cache hit.
    image_build_started=true
    local image_args=(--platform linux/amd64 --label "org.oxidepm.guard-proof.run=$container_name"
        --build-arg "BASE_IMAGE=$base" -f "$root/scripts/guard-container-test.Dockerfile")
    docker build "${image_args[@]}" --target proof --tag "$image" "$context" || return
    if ! "$recipe"; then
        docker build "${image_args[@]}" --target sudoers --tag "$sudoers_image" "$context" || return
    fi
}

run_container() {
    local phase=$1 rc=0 container_image=$image
    shift
    if [[ $phase == sudoers ]]; then
        container_image=$sudoers_image
    fi
    container_id=$(docker create --platform linux/amd64 --name "$container_name-$phase" \
        --label "oxidepm.lane=$lane" --init --network none "$@" "$container_image" "$phase") || return
    timeout --kill-after=10s 420s docker start --attach "$container_id" || rc=$?
    if [[ $(docker inspect --format '{{.State.Running}}' "$container_id") == true ]]; then
        docker stop --time 30 "$container_id" || return
        rc=1
    fi
    docker rm "$container_id" >/dev/null || return
    container_id=
    return "$rc"
}

run_suite() {
    run_container baseline &&
    run_container btrfs --privileged --user root \
        --mount "type=bind,src=$work/btrfs,dst=/proof-work" &&
    run_container sudoers --privileged --user root \
        --mount "type=bind,src=$work/btrfs,dst=/proof-work" &&
    run_container negative
}

check_host() {
    local fixture=$work/btrfs
    losetup -a > "$work/host-loops.log" || return
    findmnt --raw --noheadings --output SOURCE,TARGET > "$work/host-mounts.log" || return
    if awk -v fixture="$fixture/" 'index($0, fixture) { print; leaked = 1 } END { exit !leaked }' \
        "$work/host-loops.log" "$work/host-mounts.log"; then
        echo 'A proof loop device or mount is still present on the host.' >&2
        return 1
    fi
    if [[ -e $fixture/loops ]] && awk '
        NR == FNR { devices[$1] = 1; next }
        $1 in devices { print; leaked = 1 }
        END { exit !leaked }
    ' "$fixture/loops" "$work/host-mounts.log"; then
        echo 'A proof loop device is still mounted on the host.' >&2
        return 1
    fi
    echo 'Host loop and mount checks passed.'
}

container_results() {
    local log=$1 name line rc=0
    for name in "${scenarios[@]}"; do
        line=$(awk -v name="$name" '$0 == "PASS " name || index($0, "FAIL " name ": ") == 1' "$log")
        case "$line" in
            *$'\n'*) printf 'FAIL %s: multiple results\n' "$name"; rc=1 ;;
            'PASS '*) printf '%s\n' "$line" ;;
            'FAIL '*) printf '%s\n' "$line"; rc=1 ;;
            '') printf 'FAIL %s: no result (see %s)\n' "$name" "$log"; rc=1 ;;
        esac
    done
    return "$rc"
}

main() {
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    local log=$work/container.log rc=0
    echo "Results: $work/results.log"
    printf 'Adapters commit %s\n' "$(git -C "$root" rev-parse HEAD)"
    printf 'Core commit %s\n' "$(git -C "$core" rev-parse HEAD)"
    if ! "$recipe"; then
        echo 'aarch64: SKIPPED (emulated build not run on a shared machine)'
    fi
    : > "$log"
    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        rc=1
    elif ! prepare_context; then
        echo 'Could not prepare the Docker build context.' >&2
        rc=1
    elif ! build_image > "$log" 2>&1; then
        echo "Could not build the Docker image. See $log." >&2
        rc=1
    elif "$recipe"; then
        OXIDEPM_DOCKER_LANE="$lane" "$root/scripts/doc-commands-test.sh" "$image"
        return
    else
        echo 'Running Guard proof on linux/amd64'
        mkdir -m 0700 "$work/btrfs"
        if ! run_suite >> "$log" 2>&1; then
            echo "Container phase failed. See $log." >&2
            rc=1
        fi
    fi
    if "$recipe"; then
        return "$rc"
    fi
    check_host || rc=1
    container_results "$log" || rc=1
    return "$rc"
}

main 2>&1 | tee "$work/results.log"
