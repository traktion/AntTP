# A local Autonomi network for testing: ant-devnet runs every node, and an Anvil EVM chain for
# payments, in one container. See README.md.

ARG FOUNDRY_VERSION=v1.11.0
FROM ghcr.io/foundry-rs/foundry:${FOUNDRY_VERSION} AS foundry

# ant-node's releases don't include ant-devnet, so it is built from crates.io
FROM rust:1-trixie AS build
# keep to the version the ant-core in Cargo.toml is built for
ARG ANT_NODE_VERSION=0.24.0
ARG CARGO_BUILD_JOBS=8
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang cmake \
 && rm -rf /var/lib/apt/lists/*
RUN cargo install ant-node --version "=${ANT_NODE_VERSION}" --locked --bin ant-devnet --jobs "${CARGO_BUILD_JOBS}" --root /out

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home devnet
COPY --from=foundry /usr/local/bin/anvil /usr/local/bin/anvil
COPY --from=build /out/bin/ant-devnet /usr/local/bin/ant-devnet
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
USER devnet
WORKDIR /home/devnet
ENV DEVNET_NODES=25
# the manifest is only served once every node is running
HEALTHCHECK --interval=2s --timeout=2s --start-period=180s --retries=3 \
  CMD curl -sf "http://127.0.0.1:25000/api/devnet-manifest.json" -o /dev/null
ENTRYPOINT ["/bin/sh", "/usr/local/bin/entrypoint.sh"]
