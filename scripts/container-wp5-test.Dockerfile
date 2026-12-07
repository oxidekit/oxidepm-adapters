ARG RUST_IMAGE=rust:1.99-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

FROM ${RUST_IMAGE} AS toolchain
ARG CROSS_COMPILE=false
RUN if [ "$CROSS_COMPILE" = true ]; then \
        apt-get update && apt-get install -y --no-install-recommends \
            gcc-aarch64-linux-gnu libc6-dev-arm64-cross && \
        rustup target add aarch64-unknown-linux-gnu && \
        rm -rf /var/lib/apt/lists/*; \
    fi
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
ENV CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc

FROM ${RUNTIME_IMAGE} AS tmux-builder
ARG TMUX_VERSION=3.8
ARG TMUX_SHA256=e79c699c7e949dccd0a4a125e17b8d1261e311b16979dbc8eb34542f3966d82e
RUN apt-get update && apt-get install -y --no-install-recommends \
        bison build-essential ca-certificates curl libevent-dev libncurses-dev pkg-config && \
    curl -fsSL "https://github.com/tmux/tmux/releases/download/${TMUX_VERSION}/tmux-${TMUX_VERSION}.tar.gz" \
        -o /var/tmp/tmux.tar.gz && \
    echo "${TMUX_SHA256}  /var/tmp/tmux.tar.gz" | sha256sum -c - && \
    tar -xzf /var/tmp/tmux.tar.gz -C /var/tmp && \
    cd "/var/tmp/tmux-${TMUX_VERSION}" && \
    ./configure --prefix=/usr/local && \
    make -j"$(nproc)" && \
    install -m 0755 tmux /usr/local/bin/tmux && \
    rm -rf /var/tmp/tmux.tar.gz "/var/tmp/tmux-${TMUX_VERSION}" /var/lib/apt/lists/*

FROM ${RUNTIME_IMAGE} AS runtime
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends \
        git jq libevent-2.1-7 libevent-core-2.1-7 libncursesw6 python3 util-linux && \
    rm -rf /var/lib/apt/lists/* && useradd --create-home proof
COPY --from=tmux-builder /usr/local/bin/tmux /usr/local/bin/tmux
COPY bin-${TARGETARCH}/ /usr/local/bin/
COPY adapters-${TARGETARCH}/ /proof-adapters/
COPY oxidepm-adapters/scripts/container-wp5-scenarios.py /proof/container-wp5-scenarios.py
RUN chmod -R a+rX /proof /proof-adapters
USER proof
WORKDIR /home/proof
ENTRYPOINT ["python3", "/proof/container-wp5-scenarios.py", "run"]
