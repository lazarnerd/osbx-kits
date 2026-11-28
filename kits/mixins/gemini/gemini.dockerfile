# Isolated OCI mixin overlay for Google Gemini CLI
FROM node:22-bookworm-slim AS installer
RUN npm install --prefix /opt/harnesses/gemini @google/gemini-cli

FROM scratch
COPY --from=installer /opt/harnesses/gemini /opt/harnesses/gemini
COPY kits/mixins/gemini/gemini.yaml /usr/share/sandbox/kit/gemini/kit.yaml
COPY kits/mixins/gemini/harness.yaml /etc/relay/harnesses.d/gemini.yaml
