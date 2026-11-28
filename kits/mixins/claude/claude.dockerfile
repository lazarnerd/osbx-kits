# Isolated OCI mixin overlay for Anthropic Claude Code
FROM node:22-bookworm-slim AS installer
RUN npm install --prefix /opt/harnesses/claude @anthropic-ai/claude-code

FROM scratch
COPY --from=installer /opt/harnesses/claude /opt/harnesses/claude
COPY kits/mixins/claude/claude.yaml /usr/share/sandbox/kit/claude/kit.yaml
COPY kits/mixins/claude/harness.yaml /etc/relay/harnesses.d/claude.yaml
