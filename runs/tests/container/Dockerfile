ARG BUILDPLATFORM=linux/amd64
FROM --platform=$BUILDPLATFORM rust:1.99-bookworm AS build
ARG TARGETARCH
ARG CARGO_NET_OFFLINE=false
ENV CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
ENV CARGO_PROFILE_TEST_DEBUG=0

RUN if [ "$TARGETARCH" = arm64 ]; then \
        apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross && \
        rustup target add aarch64-unknown-linux-gnu; \
    fi

WORKDIR /build
COPY cargo-cache/ ./
COPY oxidepm/ oxidepm/
COPY oxidepm-adapters/ oxidepm-adapters/
COPY proof/fake-ssh.c /build/fake-ssh.c
RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) arch=x86_64; cc=cc ;; \
        arm64) arch=aarch64; cc=aarch64-linux-gnu-gcc ;; \
        *) exit 2 ;; \
    esac; \
    target="$arch-unknown-linux-gnu"; \
    CARGO_TARGET_DIR=/build/core-target cargo build --manifest-path oxidepm/Cargo.toml \
        --locked --release --target "$target" -p oxidepm -p oxidepmd -p oxidepm-sandbox; \
    install -D -t /out/bin "core-target/$target/release/oxidepm" \
        "core-target/$target/release/oxidepmd" "core-target/$target/release/oxidepm-sandbox"; \
    cd oxidepm-adapters; \
    export CARGO_TARGET_DIR=/build/adapters-target; \
    cargo build --locked --release -p oxidepm-adapter-bundle; \
    set --; \
    for name in runs runs-remote runs-upgrade unreal deploy ledger guard; do \
        set -- "$@" -p "oxidepm-adapter-$name"; \
    done; \
    cargo build --locked --release --target "$target" "$@"; \
    set --; \
    for name in runs runs-remote runs-upgrade unreal deploy ledger guard; do \
        install -D -m 0644 "$name/manifest.json" "/out/manifests/$name.json"; \
        set -- "$@" "$name:$CARGO_TARGET_DIR/$target/release/oxidepm-$name"; \
    done; \
    "$CARGO_TARGET_DIR/release/oxidepm-adapter-bundle" \
        --out /out/bundle --target "$target" --url-base https://test.invalid --sequence 1 "$@"; \
    cargo test --locked --target "$target" -p oxidepm-adapter-runs-matrix --no-run; \
    mkdir -p /out/matrix; \
    for harness in matrix plan oxidepm_adapter_runs_matrix; do \
        for binary in "$CARGO_TARGET_DIR/$target/debug/deps/$harness"-*; do \
            if [ -x "$binary" ]; then install "$binary" "/out/matrix/$harness"; fi; \
        done; \
        test -x "/out/matrix/$harness"; \
    done; \
    "$cc" -std=c11 -Wall -Wextra -Werror -O2 /build/fake-ssh.c -o /out/bin/ssh

FROM debian:bookworm-slim
RUN apt-get update && \
    apt-get install -y --no-install-recommends jq python3 git rsync openssh-client curl util-linux && \
    rm -rf /var/lib/apt/lists/* && useradd --create-home proof
COPY --from=build /out/bin/ /usr/local/bin/
COPY --from=build /out/bundle/ /tests/bundle/
COPY --from=build /out/manifests/ /tests/manifests/
COPY --from=build /out/matrix/ /tests/matrix/
COPY proof/ /tests/
COPY oxidepm-adapters/runs/examples/ /tests/runs-examples/
COPY oxidepm-adapters/runs/schemas/ /tests/schemas/
COPY oxidepm-adapters/unreal/examples/ /tests/unreal-examples/
COPY oxidepm-adapters/runs/tests/fixtures/ /tests/runs-fixtures/
COPY oxidepm-adapters/unreal/tests/fixtures/ /tests/unreal-fixtures/
RUN chmod -R a+rX /tests
USER proof
WORKDIR /home/proof
ENTRYPOINT ["python3", "/tests/scenarios.py"]
