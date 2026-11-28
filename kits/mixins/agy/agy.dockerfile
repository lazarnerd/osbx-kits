# Isolated OCI mixin overlay for Google Antigravity CLI (`agy`).
# Uses the official Antigravity CLI bootstrapper (SHA-512 verified native binary).
# Pass `--build-arg AGY_INSTALL_CMD=...` to override if needed.
FROM debian:bookworm-slim AS installer
ARG AGY_INSTALL_CMD="curl -fsSL https://antigravity.google/cli/install.sh | bash -s -- --dir /opt/harnesses/agy/bin"
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends bash ca-certificates curl tar \
    && rm -rf /var/lib/apt/lists/* \
    && sh -c "$AGY_INSTALL_CMD" \
    && test -x /opt/harnesses/agy/bin/agy

FROM scratch
COPY --from=installer /opt/harnesses/agy /opt/harnesses/agy
COPY kits/mixins/agy/agy.yaml /usr/share/sandbox/kit/agy/kit.yaml
COPY kits/mixins/agy/harness.yaml /etc/relay/harnesses.d/agy.yaml
