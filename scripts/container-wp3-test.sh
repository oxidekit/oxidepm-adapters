#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat >&2 <<EOF
Usage:
  $0 --selftest
  $0 [--allow-unenforced] [--require-panels] [--arch auto|x86_64|aarch64] <private-work-dir> <cargo-target-dir>
EOF
    exit 2
}

selftest=false
allow_unenforced=false
require_panels=false
arch_mode=auto

while [[ $# -gt 0 ]]; do
    case "$1" in
        --selftest) selftest=true; shift ;;
        --allow-unenforced) allow_unenforced=true; shift ;;
        --require-panels) require_panels=true; shift ;;
        --arch)
            [[ $# -ge 2 ]] || usage
            arch_mode=$2
            case "$arch_mode" in auto|x86_64|aarch64) ;; *) usage ;; esac
            shift 2
            ;;
        -h|--help) usage ;;
        --) shift; break ;;
        -*) usage ;;
        *) break ;;
    esac
done

root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
scenarios=(explainer advisor ledger artifacts judge panels)

container_results() {
    local arch=$1 log=$2 failure=$3 scenario line rc=0
    for scenario in "${scenarios[@]}"; do
        line=$(awk -v name="$arch/$scenario" '
            $0 == "PASS " name || index($0, "FAIL " name ": ") == 1 || index($0, "SKIP " name ": ") == 1
        ' "$log")
        case "$line" in
            *$'\n'*) printf 'FAIL %s/%s: multiple results\n' "$arch" "$scenario"; rc=1 ;;
            'PASS '*) printf '%s\n' "$line" ;;
            'SKIP '*)
                if [[ $scenario == panels ]] && ! "$require_panels"; then
                    printf '%s\n' "$line"
                else
                    printf 'FAIL %s/%s: unexpected skip (%s)\n' "$arch" "$scenario" "$line"
                    rc=1
                fi
                ;;
            'FAIL '*) printf '%s\n' "$line"; rc=1 ;;
            '') printf 'FAIL %s/%s: %s\n' "$arch" "$scenario" "$failure"; rc=1 ;;
        esac
    done
    return "$rc"
}

run_selftest() {
    local tmp_base=${TMPDIR:-/var/tmp}
    mkdir -p -- "$tmp_base"
    selftest_tmp=$(mktemp -d "$tmp_base/wp3-selftest.XXXXXXXX")
    trap 'rm -rf -- "${selftest_tmp:-}"' EXIT

    bash -n "$root/scripts/container-wp3-test.sh"
    PYTHONPYCACHEPREFIX="$selftest_tmp/pycache" python3 -m py_compile "$root/scripts/container-wp3-scenarios.py"
    python3 "$root/scripts/container-wp3-scenarios.py" selftest "$root"

    # Verify the host result parser on passing, missing, failing and duplicate logs.
    printf 'PASS x86_64/%s\n' "${scenarios[@]}" > "$selftest_tmp/pass.log"
    container_results x86_64 "$selftest_tmp/pass.log" missing >/dev/null
    printf 'PASS x86_64/explainer\n' > "$selftest_tmp/missing.log"
    if container_results x86_64 "$selftest_tmp/missing.log" missing >/dev/null; then
        echo 'FAIL selftest: missing scenario was not flagged' >&2
        return 1
    fi
    printf 'PASS x86_64/explainer\nPASS x86_64/explainer\n' > "$selftest_tmp/dup.log"
    if container_results x86_64 "$selftest_tmp/dup.log" missing >/dev/null; then
        echo 'FAIL selftest: duplicate scenario was not flagged' >&2
        return 1
    fi
    return 0
}

if "$selftest"; then
    [[ $# == 0 ]] || usage
    run_selftest
    exit $?
fi

[[ $# == 2 ]] || usage

lane=${OXIDEPM_DOCKER_LANE:-wp3}
if ! (LC_ALL=C; [[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]); then
    echo 'OXIDEPM_DOCKER_LANE must start with a lowercase letter or digit and contain only lowercase letters, digits and hyphens.' >&2
    exit 2
fi
if [[ $(id -u) == 0 ]]; then
    echo 'Run the container proof as an unprivileged user with Docker access.' >&2
    exit 2
fi

core=$(cd -- "$root/../oxidepm" && pwd -P)
umask 077
mkdir -p -- "$1" "$2"
work=$(mktemp -d "$(cd -- "$1" && pwd -P)/wp3.XXXXXXXX")
target=$(cd -- "$2" && pwd -P)
core_target=${OXIDEPM_CORE_TARGET_DIR:-$target/core}
mkdir -p -- "$core_target"
core_target=$(cd -- "$core_target" && pwd -P)
if [[ $core_target == "$target" ]]; then
    echo 'Use different Cargo target directories for core and adapters.' >&2
    exit 2
fi
context=$(mktemp -d "$target/wp3-context.XXXXXXXX")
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
        if ! docker image rm "$image_id" >/dev/null 2>&1; then rc=1; fi
    done
    rm -rf -- "$context"
    exit "$rc"
}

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
        --build-arg "TARGETARCH=$platform" --build-arg "CROSS_COMPILE=$cross" \
        -f "$context/oxidepm-adapters/scripts/container-wp3-test.Dockerfile" "$context" || return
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
        --init --network "$network" --user "$(id -u):$(id -g)" "$@") || return
    if [[ $phase == compile-* ]] && [[ -n ${OXIDEPM_CONTAINER_CARGO_LOCK:-} ]]; then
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
    (cd "$core" && git ls-files -z | tar --null -T - -cf - | tar -xf - -C "$context/oxidepm") || return
    (cd "$root" && git ls-files -z | tar --null -T - -cf - | tar -xf - -C "$context/oxidepm-adapters") || return
    # Vendor both locked dependency graphs offline when cached crates are available.
    if (cd "$root" && cargo vendor --locked --offline --sync "$core/Cargo.toml" "$context/vendor") \
        > "$context/cargo/config.toml" 2> "$work/vendor.log"; then
        sed -i 's|^directory = .*|directory = "/sources/vendor"|' "$context/cargo/config.toml" || return
        offline=true
        compile_network=none
    else
        rm -rf -- "$context/vendor" "$context/cargo/config.toml" || return
        echo 'Local Cargo sources are incomplete. The build will fetch the locked dependencies.'
    fi
}

compile_arch() {
    local arch=$1 platform=$2 toolchain_image=$3
    local bin_dir="$context/bin-$platform"
    local scratch="$context/cargo-$platform"
    mkdir -p "$bin_dir" "$scratch" "$work/$arch-build"/{home,tmp} || return
    run_container 5400 "compile-$arch" amd64 "$compile_network" \
        --mount "type=bind,src=$context,dst=/sources,readonly" \
        --mount "type=bind,src=$target,dst=/targets/adapters" \
        --mount "type=bind,src=$core_target,dst=/targets/core" \
        --mount "type=bind,src=$bin_dir,dst=/out-bin" \
        --mount "type=bind,src=$scratch,dst=/scratch-cargo" \
        --mount "type=bind,src=$work/$arch-build,dst=/build-work" \
        --env HOME=/build-work/home --env TMPDIR=/build-work/tmp --env CARGO_HOME=/scratch-cargo \
        --env "CARGO_NET_OFFLINE=$offline" --env CARGO_BUILD_JOBS=8 --env CARGO_INCREMENTAL=0 \
        --entrypoint bash "$toolchain_image" -euc '
            if [ -f /sources/cargo/config.toml ]; then
                cp /sources/cargo/config.toml "$CARGO_HOME/config.toml"
            fi
            triple=$1-unknown-linux-gnu
            export CARGO_TARGET_DIR=/targets/core
            cd /sources/oxidepm
            cargo build --locked --release --target "$triple" \
                --bin oxidepm --bin oxidepmd --bin oxidepm-sandbox
            install -m 0755 -t /out-bin "$CARGO_TARGET_DIR/$triple/release/"{oxidepm,oxidepmd,oxidepm-sandbox}
            export CARGO_TARGET_DIR=/targets/adapters
            cd /sources/oxidepm-adapters
            cargo build --locked --release --target "$triple" \
                --bin oxidepm-explainer --bin oxidepm-ledger --bin oxidepm-artifacts --bin oxidepm-ui-web
            install -m 0755 -t /out-bin \
                "$CARGO_TARGET_DIR/$triple/release/"{oxidepm-explainer,oxidepm-ledger,oxidepm-artifacts,oxidepm-ui-web}
        ' bash "$arch"
}

package_local_adapters() {
    local platform=$1
    local bin_dir="$context/bin-$platform"
    local out_dir="$context/adapters-$platform"
    mkdir -p "$out_dir" || return
    local name manifest exe kind stage archive digest
    for name in explainer ledger artifacts ui-web; do
        manifest="$context/oxidepm-adapters/$name/manifest.json"
        exe=$(jq -r '.exec' "$manifest")
        kind=$(jq -r '.kind' "$manifest")
        stage="$context/pkg-$platform-$name"
        mkdir -p "$stage" || return
        install -m 0644 "$manifest" "$stage/manifest.json" || return
        install -m 0755 "$bin_dir/$exe" "$stage/$exe" || return
        archive="$out_dir/$name.tar.gz"
        tar --format=gnu -czf "$archive" -C "$stage" manifest.json "$exe" || return
        digest=$(sha256sum "$archive")
        printf '%s\n' "${digest%% *}" > "$out_dir/$name.sha256"
        printf '%s\n' "$kind" > "$out_dir/$name.kind"
        rm -rf -- "$stage"
    done
    chmod -R a+rX "$bin_dir" "$out_dir"
}

run_arch() {
    local arch=$1 platform=$2 toolchain_image=$3 rc=0 container_rc=0
    local arch_dir="$work/$arch"
    local log="$work/$arch.log"
    mkdir -p "$arch_dir" || return
    : > "$log"

    printf 'Building release binaries for %s\n' "$arch"
    if ! compile_arch "$arch" "$platform" "$toolchain_image" > "$work/$arch-build.log" 2>&1; then
        echo "Release build failed for $arch. See $work/$arch-build.log." >&2
        container_results "$arch" "$log" 'release build failed' || true
        return 1
    fi
    if ! package_local_adapters "$platform"; then
        echo "Adapter packaging failed for $arch." >&2
        return 1
    fi
    if ! build_image "$platform" runtime > "$work/$arch-image.log" 2>&1; then
        echo "Runtime image build failed for $arch. See $work/$arch-image.log." >&2
        container_results "$arch" "$log" 'runtime image build failed' || true
        return 1
    fi

    local flags=()
    if "$allow_unenforced"; then flags+=(--allow-unenforced); fi
    if "$require_panels"; then flags+=(--require-panels); fi

    printf 'Running WP3 container scenarios on linux/%s\n' "$platform"
    run_container 600 scenarios "$platform" none \
        --mount "type=bind,src=$arch_dir,dst=/proof-work" \
        "$image" "$arch" "${flags[@]}" > "$log" 2>&1 || container_rc=$?
    if [[ $container_rc != 0 ]]; then
        printf 'Container phase for %s exited %s (see %s)\n' "$arch" "$container_rc" "$log"
        rc=1
    fi
    if ! container_results "$arch" "$log" 'scenario did not run or report a result'; then
        rc=1
    fi

    if [[ -d $context/bin-amd64 && -d $context/adapters-amd64 ]]; then
        local judge_flags=()
        if "$allow_unenforced"; then judge_flags+=(--allow-unenforced); fi
        if ! PATH="$context/bin-amd64:$PATH" python3 "$root/scripts/container-wp3-scenarios.py" \
            judge "$arch_dir" "$root/scripts/wp3-judge.toml" "$context/adapters-amd64" "$arch" "${judge_flags[@]}"; then
            rc=1
        fi
    else
        printf 'FAIL %s/verdict: x86_64 host judge binaries unavailable\n' "$arch"
        rc=1
    fi
    return "$rc"
}

main() {
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    local cross=false rc=0 compile_network=bridge offline=false image
    local adapters_commit core_commit toolchain_image
    local arches=()
    adapters_commit=$(git -C "$root" rev-parse HEAD) || return
    core_commit=$(git -C "$core" rev-parse HEAD) || return

    echo "Results: $work/results.log"
    printf 'Adapters commit: %s\n' "$adapters_commit"
    printf 'Core commit: %s\n' "$core_commit"

    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        return 1
    fi

    local qemu_ready=false
    if docker buildx version >/dev/null 2>&1 &&
        awk '$0 == "enabled" { found = 1 } END { exit !found }' \
            /proc/sys/fs/binfmt_misc/qemu-aarch64 2>/dev/null; then
        qemu_ready=true
    fi

    case "$arch_mode" in
        x86_64)
            arches=(x86_64)
            echo 'aarch64: SKIPPED (not requested)'
            ;;
        aarch64)
            if ! "$qemu_ready"; then
                echo 'aarch64: SKIPPED (no emulation available)'
                return 1
            fi
            arches=(x86_64 aarch64)
            cross=true
            ;;
        auto)
            arches=(x86_64)
            if "$qemu_ready"; then
                arches+=(aarch64)
                cross=true
                echo 'aarch64: ENABLED (docker buildx and qemu-aarch64 available)'
            else
                echo 'aarch64: SKIPPED (no emulation available)'
            fi
            ;;
    esac

    if ! prepare_context; then
        echo 'Could not prepare the Docker build context.' >&2
        return 1
    fi
    if ! build_image amd64 toolchain "$cross" > "$work/toolchain.log" 2>&1; then
        echo "Toolchain image build failed. See $work/toolchain.log." >&2
        return 1
    fi
    toolchain_image=$image

    local arch platform
    for arch in "${arches[@]}"; do
        case "$arch" in x86_64) platform=amd64 ;; aarch64) platform=arm64 ;; esac
        if [[ $arch_mode == aarch64 && $arch == x86_64 ]]; then
            # Build x86_64 host judge binaries only.
            if ! compile_arch x86_64 amd64 "$toolchain_image" > "$work/x86_64-build.log" 2>&1 ||
                ! package_local_adapters amd64; then
                echo 'Failed to build x86_64 host judge binaries.' >&2
                return 1
            fi
            continue
        fi
        run_arch "$arch" "$platform" "$toolchain_image" || rc=1
    done

    for file in wp3-result.json wp3-features.json judge-result.json; do
        if [[ -f $work/x86_64/$file ]]; then
            cp -f -- "$work/x86_64/$file" "$work/$file"
        fi
    done

    if [[ $rc == 0 ]]; then
        echo 'PASS judge'
    else
        echo 'FAIL judge'
    fi
    return "$rc"
}

main 2>&1 | tee "$work/results.log"
