# Isolated OCI mixin overlay for OpenAI Codex CLI
FROM node:22-bookworm-slim AS installer
RUN npm install --prefix /opt/harnesses/codex @openai/codex

FROM scratch
COPY --from=installer /opt/harnesses/codex /opt/harnesses/codex
COPY kits/mixins/codex/codex.yaml /usr/share/sandbox/kit/codex/kit.yaml
COPY kits/mixins/codex/harness.yaml /etc/relay/harnesses.d/codex.yaml
