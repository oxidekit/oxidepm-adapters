#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 WORKDIR TARGETDIR" >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-runs}
if [[ ! $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]; then
    echo 'Invalid OXIDEPM_DOCKER_LANE: use lowercase letters, digits and hyphens.' >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "$0")/../../.." && pwd)
core=$(cd -- "$root/../oxidepm" && pwd)
umask 077
mkdir -p -- "$1" "$2"
target_dir=$(cd -- "$2" && pwd -P)
work_dir=$(cd -- "$1" && pwd -P)
for dir in "$target_dir" "$work_dir"; do
    if [[ $dir == /tmp || $dir == /tmp/* ]]; then
        echo 'Use a work directory and target directory outside /tmp.' >&2
        exit 2
    fi
done
work=$(mktemp -d "$work_dir/runs.XXXXXXXX")
suffix=${work##*.}
suffix=${suffix,,}
context=$(mktemp -d "$target_dir/runs-context.XXXXXXXX")
trap 'rm -rf -- "$context"' EXIT
export CARGO_TARGET_DIR=$target_dir CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export TMPDIR=${TMPDIR:-$work/tmp}
mkdir -p -- "$TMPDIR"
unset OXIDEPM_HOME OXIDEPM_SOCKET OXIDEPM_ACTOR OXIDEPM_TEST_LANDLOCK_ABI

scenario_names=$(PYTHONDONTWRITEBYTECODE=1 python3 "$root/runs/tests/container/results.py" names)
mapfile -t scenarios <<< "$scenario_names"
build_lock=()
if [[ -n ${OXIDEPM_CONTAINER_BUILD_LOCK:-} ]]; then
    build_lock=(flock -o "$OXIDEPM_CONTAINER_BUILD_LOCK")
fi

copy_tracked() (
    cd -- "$1"
    dest=$2
    shift 2
    mkdir -p -- "$dest"
    git ls-files -z -- "$@" | tar --null -T - -cf - | tar -xf - -C "$dest"
)

prepare_context() {
    mkdir -p "$context/cargo-cache/.cargo" "$context/proof"
    copy_tracked "$core" "$context/oxidepm" Cargo.toml Cargo.lock crates || return
    copy_tracked "$root" "$context/oxidepm-adapters" Cargo.toml Cargo.lock '*/Cargo.toml' '*/src/*' \
        '*/tests/*' '*/examples/*' '*/schemas/*' '*/fixtures/*' '*/assets/*' '*/templates/*' \
        '*/manifest.json' '*/README.md' '*/build.rs' \
        ':!runs/tests/container/**' ':!unreal/tests/container/**' || return
    install -m 0644 -t "$context/proof" "$root/runs/tests/container/"{scenarios.py,fake-ssh.c,run_cases.py,approval_cases.py,results.py} || return
    install -m 0644 "$root/unreal/tests/container/scenarios.py" "$context/proof/unreal_cases.py" || return
    install -m 0644 "$root/runs/README.md" "$context/proof/runs-readme.md" || return
    copy_tracked "$root" "$context/proof" 'docs/recipes/*.md' || return

    offline=false
    if (cd "$context/cargo-cache" &&
        cargo vendor --locked --offline --manifest-path "$root/Cargo.toml" --sync "$core/Cargo.toml" vendor) \
        > "$context/cargo-cache/.cargo/config.toml" 2> "$work/vendor.log"; then
        offline=true
    else
        rm -rf -- "$context/cargo-cache/vendor" "$context/cargo-cache/.cargo/config.toml" || return
        echo 'Local Cargo sources unavailable. The image build will fetch the locked dependencies.'
    fi
}

run_container() (
    local arch=$1 platform=$2 id='' image_built=0 rc=0
    local name="oxd-$lane-runs-$suffix-$platform"
    cleanup() {
        if [[ -n $id ]]; then
            if [[ $(docker inspect --format '{{.State.Running}}' "$id") == true ]]; then
                docker stop "$id" >&2
            fi
            docker rm "$id" >&2
        fi
        if [[ $image_built == 1 ]]; then
            docker image rm "$name" >&2
        fi
    }
    trap cleanup EXIT

    "${build_lock[@]}" docker build --platform "linux/$platform" --tag "$name" \
        --label "oxidepm.lane=$lane" --label "oxidepm.run=$name" \
        --build-arg "TARGETARCH=$platform" --build-arg "CARGO_NET_OFFLINE=$offline" \
        -f "$root/runs/tests/container/Dockerfile" "$context" || return
    image_built=1
    id=$(docker create --platform "linux/$platform" --name "$name" --label "oxidepm.lane=$lane" \
        --init --network none "$name" "$arch") || return
    timeout --kill-after=10s 600s docker start --attach "$id" || rc=$?
    mkdir -p "$work/$arch"
    docker cp "$id:/home/proof/results/." "$work/$arch/" || rc=1
    return "$rc"
)

report_results() {
    local arch=$1 log=$2 scenario line rc=0
    for scenario in "${scenarios[@]}"; do
        line=$(awk -v name="$arch/$scenario" '$0 == "PASS " name ||
            index($0, "FAIL " name ": ") == 1 || index($0, "SKIP " name ": ") == 1' "$log")
        case "$line" in
            *$'\n'*) printf 'FAIL %s/%s: multiple results\n' "$arch" "$scenario"; rc=1 ;;
            'PASS '*|'SKIP '*) printf '%s\n' "$line" ;;
            'FAIL '*) printf '%s\n' "$line"; rc=1 ;;
            '') printf 'FAIL %s/%s: scenario did not report a result\n' "$arch" "$scenario"; rc=1 ;;
        esac
    done
    return "$rc"
}

main() {
    echo "Results: $work/results.log"
    local arch platform log rc=0
    local arches=(x86_64)
    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A usable native x86_64 Docker engine is required.' >&2
        return 1
    fi
    if docker buildx version >/dev/null 2>&1; then
        export DOCKER_BUILDKIT=1
        if awk '$0 == "enabled" { found = 1 } END { exit !found }' \
            /proc/sys/fs/binfmt_misc/qemu-aarch64 2>/dev/null; then
            arches+=(aarch64)
        fi
    else
        export DOCKER_BUILDKIT=0
    fi
    if [[ ${#arches[@]} == 1 ]]; then
        echo 'aarch64: SKIPPED (no emulation available)'
    fi
    prepare_context || return
    for arch in "${arches[@]}"; do
        case "$arch" in x86_64) platform=amd64 ;; aarch64) platform=arm64 ;; esac
        log="$work/$arch.log"
        printf 'Building and testing linux/%s\n' "$platform"
        if [[ ${#build_lock[@]} != 0 ]] && ! flock -n "$OXIDEPM_CONTAINER_BUILD_LOCK" true; then
            printf 'Waiting for the shared build lock (%s)\n' "$OXIDEPM_CONTAINER_BUILD_LOCK"
        fi
        if ! run_container "$arch" "$platform" > "$log" 2>&1; then
            printf 'Container phase failed for %s (see %s)\n' "$arch" "$log"
            rc=1
        fi
        report_results "$arch" "$log" || rc=1
        if [[ $rc != 0 ]]; then
            break
        fi
    done
    PYTHONDONTWRITEBYTECODE=1 python3 "$root/runs/tests/container/results.py" "$work" || rc=1
    return "$rc"
}

main 2>&1 | tee "$work/results.log"
