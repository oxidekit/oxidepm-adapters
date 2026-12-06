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

FROM ${RUNTIME_IMAGE} AS runtime
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends \
        jq python3 util-linux && \
    rm -rf /var/lib/apt/lists/* && useradd --create-home proof
COPY bin-${TARGETARCH}/ /usr/local/bin/
COPY adapters-${TARGETARCH}/ /proof-adapters/
COPY oxidepm-adapters/scripts/container-wp3-scenarios.py /proof/container-wp3-scenarios.py
RUN chmod -R a+rX /proof /proof-adapters
USER proof
WORKDIR /home/proof
ENTRYPOINT ["python3", "/proof/container-wp3-scenarios.py", "run"]
