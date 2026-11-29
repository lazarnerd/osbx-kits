# Build context: repository root (`docker build -f kits/workload/relay/relay.dockerfile .`)
#
# cargo-chef splits the Rust build so dependencies get their own layer: the
# `cook` layer is keyed only on recipe.json (dependency graph + Cargo.lock),
# so source-only changes reuse it from the registry/gha layer cache and only
# the workspace crates are recompiled.
FROM lukemathwalker/cargo-chef:latest-rust-1-bookworm AS chef
WORKDIR /src
COPY rust-toolchain.toml ./

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p relay-cli --bin relay --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p relay-cli --bin relay

# Bundle Node.js 22 runtime so Node-based harness mixins (claude, codex, gemini, opencode)
# run cleanly on Ubuntu 24.04 without requiring each mixin to duplicate Node.
FROM node:22-bookworm-slim AS node_runtime

FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends \
       bash ca-certificates curl fd-find git jq less locales \
       openssh-client python3 python3-pip ripgrep sudo unzip xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf /usr/bin/fdfind /usr/local/bin/fd \
    && locale-gen en_US.UTF-8

COPY --from=node_runtime /usr/local/bin/node /usr/local/bin/node
COPY --from=node_runtime /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -sf /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -sf /usr/local/lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx

RUN userdel -r ubuntu 2>/dev/null || true \
    && groupdel ubuntu 2>/dev/null || true \
    && useradd -m -u 1000 -s /bin/bash -G sudo agent \
    && echo 'agent ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/agent \
    && chmod 0440 /etc/sudoers.d/agent

COPY --from=builder /src/target/release/relay /usr/local/bin/relay
COPY kits/workload/relay/relay.yaml /usr/share/sandbox/kit/relay/kit.yaml

RUN mkdir -p /etc/relay/harnesses.d /opt/harnesses \
       /home/agent/.local/share/relay \
       /home/agent/.local/share/relay-accounts \
       /home/agent/.gemini \
       /home/agent/.claude \
       /home/agent/.cargo \
       /home/agent/.cache/sccache \
    && chown -R agent:agent /home/agent

ENV LANG=en_US.UTF-8 \
    TERM=xterm-256color \
    RELAY_HOME=/home/agent/.local/share/relay \
    RELAY_ACCOUNTS_HOME=/home/agent/.local/share/relay-accounts \
    CLAUDE_CONFIG_DIR=/home/agent/.claude \
    PATH="/usr/local/bin:/usr/bin:/bin"

USER agent
WORKDIR /workspace
ENTRYPOINT ["/usr/local/bin/relay"]
