ARG BUILDPLATFORM=linux/amd64
FROM --platform=$BUILDPLATFORM rust:1.99-bookworm AS build
ARG TARGETARCH=amd64
ARG CARGO_NET_OFFLINE=false
ENV CARGO_BUILD_JOBS=8

RUN if [ "$TARGETARCH" = arm64 ]; then \
        apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross && \
        rustup target add aarch64-unknown-linux-gnu; \
    fi
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY cargo-cache/ ./
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
RUN set -eu; \
    case "$TARGETARCH" in amd64) target=x86_64 ;; arm64) target=aarch64 ;; esac; \
    cargo build --locked --workspace --release --target "$target-unknown-linux-gnu"; \
    install -D -t /out "target/$target-unknown-linux-gnu/release/oxidepm" \
        "target/$target-unknown-linux-gnu/release/oxidepmd" \
        "target/$target-unknown-linux-gnu/release/oxidepm-sandbox"

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends jq python3 util-linux && \
    rm -rf /var/lib/apt/lists/* && useradd --create-home oxidepm
COPY --from=build /out/ /usr/local/bin/
COPY container-core-scenarios.py core-status-hold-approve.md /tests/
USER oxidepm
WORKDIR /home/oxidepm
ENTRYPOINT ["python3", "/tests/container-core-scenarios.py"]
