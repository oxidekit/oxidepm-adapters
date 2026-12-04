#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 <private-work-directory> <cargo-target-directory>" >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-watch-view}
if ! (LC_ALL=C; [[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]); then
    echo 'OXIDEPM_DOCKER_LANE must start with a lowercase letter or digit and contain only lowercase letters, digits and hyphens.' >&2
    exit 2
fi
if [[ $(id -u) == 0 ]]; then
    echo 'Run the container proof as an unprivileged user with Docker access.' >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
core=$(cd -- "$root/../oxidepm" && pwd -P)
umask 077
mkdir -p -- "$1" "$2"
work=$(mktemp -d "$(cd -- "$1" && pwd -P)/watch-view.XXXXXXXX")
target=$(cd -- "$2" && pwd -P)
core_target=${OXIDEPM_CORE_TARGET_DIR:-$target/core}
mkdir -p -- "$core_target"
core_target=$(cd -- "$core_target" && pwd -P)
if [[ $core_target == "$target" ]]; then
    echo 'Use different Cargo target directories for core and adapters.' >&2
    exit 2
fi
context=$(mktemp -d "$target/watch-view-context.XXXXXXXX")
suffix=$(printf '%s' "${work##*.}" | LC_ALL=C tr '[:upper:]' '[:lower:]')
export CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
if command -v setfacl >/dev/null; then
    setfacl -k "$work" "$context"
fi

container_id=
images=()
cleanup() {
    local rc=$?
    trap - EXIT
    if ! remove_container; then rc=1; fi
    for image_id in "${images[@]}"; do
        if ! docker image rm "$image_id" >/dev/null; then rc=1; fi
    done
    rm -rf -- "$context"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

remove_container() {
    if [[ -z $container_id ]]; then
        return 0
    fi
    docker stop --time 15 "$container_id" >/dev/null || return
    docker rm "$container_id" >/dev/null || return
    container_id=
}

build_image() {
    local platform=$1 stage=$2 cross=${3:-false}
    image="oxd-$lane-$suffix-$stage-$platform"
    local iid="$work/$stage-$platform.iid"
    docker build --platform "linux/$platform" --target "$stage" --tag "$image" \
        --iidfile "$iid" --label "oxidepm.lane=$lane" --label "oxidepm.run=$image" \
        --build-arg "CROSS_COMPILE=$cross" \
        -f "$context/oxidepm-adapters/scripts/container-wp3a.Dockerfile" "$context" || return
    images+=("$(cat "$iid")")
}

run_container() {
    local timeout_secs=$1 phase=$2 platform=$3 network=$4 rc=0
    shift 4
    if [[ -n $container_id ]]; then
        echo 'The previous proof container has not been removed.' >&2
        return 1
    fi
    container_id=$(docker create --platform "linux/$platform" \
        --name "oxd-$lane-$suffix-$phase-$platform" --label "oxidepm.lane=$lane" \
        --init --network "$network" --user "$(id -u):$(id -g)" \
        --mount "type=bind,src=$context,dst=/sources,readonly" "$@") || return
    if [[ $phase == compile-* || $phase == browser ]] && [[ -n ${OXIDEPM_CONTAINER_CARGO_LOCK:-} ]]; then
        flock -o "$OXIDEPM_CONTAINER_CARGO_LOCK" \
            timeout --kill-after=15s "$timeout_secs" docker start --attach "$container_id" || rc=$?
    else
        timeout --kill-after=15s "$timeout_secs" docker start --attach "$container_id" || rc=$?
    fi
    if [[ $(docker inspect --format '{{.State.Running}}' "$container_id") == false ]]; then
        local exit_code
        exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$container_id") || return
        if [[ $rc == 0 ]]; then rc=$exit_code; fi
    elif [[ $rc == 0 ]]; then
        rc=1
    fi
    remove_container || return
    return "$rc"
}

prepare_context() {
    mkdir -p "$context/oxidepm" "$context/oxidepm-adapters" "$context/cargo" || return
    git -C "$core" archive "$core_commit" | tar -xf - -C "$context/oxidepm" || return
    git -C "$root" archive "$adapters_commit" | tar -xf - -C "$context/oxidepm-adapters" || return
    # Keep one cache configuration for both locked dependency graphs.
    if (cd "$root" && cargo vendor --locked --offline --sync "$core/Cargo.toml" "$context/vendor") \
        > "$context/cargo/config.toml" 2> "$work/vendor.log"; then
        sed -i "s|^directory = .*|directory = \"/sources/vendor\"|" "$context/cargo/config.toml" || return
        offline=true
        network=none
    else
        rm -rf "$context/vendor" "$context/cargo/config.toml" || return
        echo 'Local Cargo sources are incomplete. The build will fetch the locked dependencies.'
    fi
}

cargo_container() {
    local timeout_secs=$1 phase=$2 platform=$3
    shift 3
    run_container "$timeout_secs" "$phase" "$platform" "$network" \
        --mount "type=bind,src=$target,dst=/targets/adapters" \
        --mount "type=bind,src=$core_target,dst=/targets/core" \
        --mount "type=bind,src=$scratch,dst=/scratch" \
        --mount "type=bind,src=$work/$arch-work,dst=/proof-work" \
        --env HOME=/proof-work/home --env TMPDIR=/proof-work/tmp --env CARGO_HOME=/scratch/cargo \
        --env "CARGO_NET_OFFLINE=$offline" --env CARGO_BUILD_JOBS=8 --env CARGO_INCREMENTAL=0 \
        --entrypoint bash "$image" -euc '
            if [ -f /sources/cargo/config.toml ]; then
                cp /sources/cargo/config.toml "$CARGO_HOME/config.toml"
            fi
            exec bash -euc "$@"
        ' bash "$@"
}

compile_arch() {
    local arch=$1
    cargo_container 5400 "compile-$arch" amd64 '
        export CARGO_TARGET_DIR=/targets/core
        triple=$1-unknown-linux-gnu
        cd /sources/oxidepm
        cargo build --locked --release --target "$triple" --bin oxidepm --bin oxidepmd --bin oxidepm-sandbox
        install -m 0755 -t /scratch/bin "$CARGO_TARGET_DIR/$triple/release/"{oxidepm,oxidepmd,oxidepm-sandbox}
        export CARGO_TARGET_DIR=/targets/adapters
        cd /sources/oxidepm-adapters
        cargo build --locked --release --target "$triple" \
            --bin oxidepm-sentinel --bin oxidepm-sentinel-scan --bin oxidepm-ui-web --bin oxidepm-notifier
        cargo build --locked --release --target "$triple" -p oxidepm-adapter-sentinel --example fake_secret_service
        install -m 0755 -t /scratch/bin "$CARGO_TARGET_DIR/$triple/release/"{oxidepm-sentinel,oxidepm-sentinel-scan,oxidepm-ui-web,oxidepm-notifier,examples/fake_secret_service}
    ' bash "$arch"
}

run_browser() {
    local arch=$1 platform=$2 rc=0
    if ! build_image "$platform" browser; then
        return 1
    fi
    cargo_container 5400 browser "$platform" '
        if [ -f /chromium-unavailable ]; then
            echo "BROWSER UNAVAILABLE"
            exit 0
        fi
        export OXIDEPM_HOME="$HOME/browser-home" OXIDEPM_REQUIRE_BROWSER=1
        export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
        export OXIDEPM_CORE_DIR=/sources/oxidepm OXIDEPM_CORE_TARGET_DIR=/targets/core/browser
        export CARGO_TARGET_DIR=/targets/adapters/browser
        cd /sources/oxidepm-adapters
        if cargo test --locked -p oxidepm-adapter-ui-web --test browser -- --nocapture; then
            echo "PASS $1/browser"
        else
            echo "FAIL $1/browser: dashboard browser smoke failed"
            exit 1
        fi
    ' bash "$arch" || rc=$?
    return "$rc"
}

run_arch() {
    local arch=$1 platform=$2 rc=0 toolchain_image=$3
    scratch="$context/$arch"
    mkdir -p "$scratch"/{bin,cargo} "$work/$arch-work"/{home,tmp,state} || return
    image=$toolchain_image
    printf 'Building release binaries for %s\n' "$arch"
    if ! compile_arch "$arch" > "$work/$arch-build.log" 2>&1; then
        echo "Release build failed. See $work/$arch-build.log." >&2
        return 1
    fi
    if ! build_image "$platform" runtime > "$work/$arch-image.log" 2>&1; then
        echo "Runtime image build failed. See $work/$arch-image.log." >&2
        return 1
    fi
    run_container 600 scenarios "$platform" none \
        --mount "type=bind,src=$scratch/bin,dst=/proof-bin,readonly" \
        --mount "type=bind,src=$work/$arch-work/state,dst=/proof-work" \
        "$image" "$arch" > "$work/$arch.log" 2>&1 || rc=$?
    if [[ $rc == 0 ]]; then
        run_browser "$arch" "$platform" > "$work/$arch-browser.log" 2>&1 || rc=$?
    fi
    return "$rc"
}

main() {
    local cross=false rc=0 network=bridge offline=false image scratch
    local adapters_commit core_commit toolchain_image
    adapters_commit=$(git -C "$root" rev-parse HEAD) || return
    core_commit=$(git -C "$core" rev-parse HEAD) || return
    if awk '$0 == "enabled" { found = 1 } END { exit !found }' \
        /proc/sys/fs/binfmt_misc/qemu-aarch64 2>/dev/null; then
        cross=true
    else
        echo 'aarch64: SKIPPED (no emulation available)'
    fi

    echo "Results: $work/wp3a-results.json"
    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        rc=1
    elif ! prepare_context; then
        echo 'Could not prepare the Docker build context.' >&2
        rc=1
    elif ! build_image amd64 toolchain "$cross" > "$work/toolchain.log" 2>&1; then
        echo "Toolchain image build failed. See $work/toolchain.log." >&2
        rc=1
    else
        toolchain_image=$image
        run_arch x86_64 amd64 "$toolchain_image" || rc=1
        if "$cross"; then
            run_arch aarch64 arm64 "$toolchain_image" || rc=1
        fi
    fi
    python3 "$root/scripts/container-wp3a-scenarios.py" summarize \
        "$work" "$adapters_commit" "$core_commit" "$cross" || rc=1
    return "$rc"
}

main
