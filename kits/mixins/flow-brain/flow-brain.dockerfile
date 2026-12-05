# Isolated OCI mixin overlay for Flow Brain (https://github.com/DaRealHansForSure/flow).
# Build context: repository root (`docker build -f kits/mixins/flow-brain/flow-brain.dockerfile .`)
#
# Installs the prebuilt `flow-browser-linux-x64.tar.gz` release (including its private Node 24
# runtime, bundled Git, native FalkorDBLite, and node-llama-cpp) into /opt/flow-brain, pre-bakes
# the EmbeddingGemma-300M Q8_0 GGUF model for offline use, and stages the isolated `flow` wrapper
# and `lifecycle@1` startup hook.
FROM ubuntu:24.04 AS installer
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
ENV DEBIAN_FRONTEND=noninteractive

ARG FLOW_VERSION=latest
ARG EMBEDDING_MODEL_URL=https://huggingface.co/ggml-org/embeddinggemma-300M-GGUF/resolve/main/embeddinggemma-300M-Q8_0.gguf
ARG EMBEDDING_MODEL_SHA256=""

RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends bash ca-certificates curl libgomp1 tar \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/flow-brain/lib \
    && cp -a /usr/lib/x86_64-linux-gnu/libgomp.so.1* /opt/flow-brain/lib/ \
    && chmod -R a+rX /opt/flow-brain/lib

# 1. Pre-bake EmbeddingGemma-300M Q8_0 GGUF in its own layer for layer-cache reuse across Flow updates.
#    Filename matches node-llama-cpp's parseModelUri() output for
#    `hf:ggml-org/embeddinggemma-300M-GGUF/embeddinggemma-300M-Q8_0.gguf`.
RUN mkdir -p /opt/flow-brain/models \
    && MODEL_FILE="/opt/flow-brain/models/hf_ggml-org_embeddinggemma-300M-Q8_0.gguf" \
    && curl --fail --show-error --location --retry 3 --connect-timeout 20 --max-time 900 \
         "$EMBEDDING_MODEL_URL" --output "$MODEL_FILE" \
    && test -s "$MODEL_FILE" \
    && [ "$(head -c 4 "$MODEL_FILE")" = "GGUF" ] \
    && if [ -n "$EMBEDDING_MODEL_SHA256" ]; then \
         printf '%s  %s\n' "$EMBEDDING_MODEL_SHA256" "$MODEL_FILE" | sha256sum -c -; \
       fi \
    && chmod 0644 "$MODEL_FILE"

# 2. Download, SHA256-verify, and install `flow-browser-linux-x64.tar.gz` into /opt/flow-brain.
COPY kits/mixins/flow-brain/patch-flow.mjs /tmp/patch-flow.mjs
RUN ASSET="flow-browser-linux-x64.tar.gz" \
    && case "$FLOW_VERSION" in \
         latest|"") BASE_URL="https://github.com/DaRealHansForSure/flow/releases/latest/download" ;; \
         flow-v*)   BASE_URL="https://github.com/DaRealHansForSure/flow/releases/download/${FLOW_VERSION}" ;; \
         *)         BASE_URL="https://github.com/DaRealHansForSure/flow/releases/download/flow-v${FLOW_VERSION}" ;; \
       esac \
    && TMP="$(mktemp -d)" \
    && trap 'rm -rf "$TMP"' EXIT \
    && curl --fail --show-error --location --retry 3 --connect-timeout 20 --max-time 900 \
         "${BASE_URL}/${ASSET}" --output "${TMP}/${ASSET}" \
    && curl --fail --show-error --location --retry 3 --connect-timeout 20 --max-time 60 \
         "${BASE_URL}/${ASSET}.sha256" --output "${TMP}/${ASSET}.sha256" \
    && read -r FLOW_SHA CHECKSUM_NAME < "${TMP}/${ASSET}.sha256" \
    && [ "$CHECKSUM_NAME" = "$ASSET" ] \
    && (cd "$TMP" && sha256sum -c "${ASSET}.sha256") \
    && mkdir -p "${TMP}/bundle" \
    && tar --no-same-owner -xzf "${TMP}/${ASSET}" -C "${TMP}/bundle" \
    && FLOW_RELEASE_HOME=/opt/flow-brain \
         "${TMP}/bundle/runtime/bin/node" --disable-warning=ExperimentalWarning \
         "${TMP}/bundle/scripts/flow-release.mjs" install-bundle \
         "${TMP}/bundle" "$FLOW_SHA" --prefix /opt/flow-brain \
    && /opt/flow-brain/current/runtime/bin/node /tmp/patch-flow.mjs /opt/flow-brain/current \
    && rm -f /tmp/patch-flow.mjs \
    && chmod -R a+rX /opt/flow-brain/releases \
    && /opt/flow-brain/current/runtime/bin/node \
         --disable-warning=ExperimentalWarning \
         /opt/flow-brain/current/apps/server/src/bin.ts --version \
    && rm -f /opt/flow-brain/update-lock.sqlite* /opt/flow-brain/command-lock.sqlite*

COPY kits/mixins/flow-brain/flow-wrapper.sh /usr/local/bin/flow
COPY kits/mixins/flow-brain/flow-wrapper.sh /opt/flow-brain/bin/flow
COPY kits/mixins/flow-brain/flow-brain-start.sh /opt/flow-brain/bin/flow-brain-start
RUN chmod 0755 /usr/local/bin/flow /opt/flow-brain/bin/flow /opt/flow-brain/bin/flow-brain-start \
    && bash -n /usr/local/bin/flow \
    && bash -n /opt/flow-brain/bin/flow-brain-start \
    && /usr/local/bin/flow --help >/dev/null

FROM scratch
COPY --from=installer /opt/flow-brain /opt/flow-brain
COPY --from=installer /usr/local/bin/flow /usr/local/bin/flow
COPY kits/mixins/flow-brain/flow-brain.yaml /usr/share/sandbox/kit/flow-brain/kit.yaml
