# Isolated OCI mixin overlay for OpenCode
FROM node:22-bookworm-slim AS installer
RUN npm install --prefix /opt/harnesses/opencode opencode-ai

FROM scratch
COPY --from=installer /opt/harnesses/opencode /opt/harnesses/opencode
COPY kits/mixins/opencode/opencode.yaml /usr/share/sandbox/kit/opencode/kit.yaml
COPY kits/mixins/opencode/harness.yaml /etc/relay/harnesses.d/opencode.yaml
