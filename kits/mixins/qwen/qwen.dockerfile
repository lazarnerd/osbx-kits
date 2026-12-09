# Isolated OCI mixin overlay for Qwen Code
FROM node:22-bookworm-slim AS installer
ARG QWEN_CODE_VERSION=0.29.8
RUN npm install --prefix /opt/harnesses/qwen "@qwen-code/qwen-code@${QWEN_CODE_VERSION}"

FROM scratch
COPY --from=installer /opt/harnesses/qwen /opt/harnesses/qwen
COPY --chmod=0755 kits/mixins/qwen/qwen-launcher.sh /usr/local/bin/qwen
COPY kits/mixins/qwen/qwen.yaml /usr/share/sandbox/kit/qwen/kit.yaml
