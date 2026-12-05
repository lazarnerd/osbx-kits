# Isolated OCI mixin overlay for Gortex (`https://github.com/zzet/gortex`).
# Build context: repository root (`docker build -f kits/mixins/gortex/gortex.dockerfile .`)
# Pass `--build-arg GORTEX_VERSION=v0.64.12` (or `0.64.12`) to pin a specific release.
FROM ubuntu:24.04 AS installer
ENV DEBIAN_FRONTEND=noninteractive
ARG GORTEX_VERSION=latest
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends ca-certificates curl tar \
    && rm -rf /var/lib/apt/lists/* \
    && if [ "$GORTEX_VERSION" = "latest" ]; then \
         TAG=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/zzet/gortex/releases/latest | sed 's#.*/tag/##'); \
       else \
         TAG="v${GORTEX_VERSION#v}"; \
       fi \
    && echo "$TAG" | grep -Eq '^v[0-9]' \
    && BASE_URL="https://github.com/zzet/gortex/releases/download/${TAG}" \
    && mkdir -p /tmp/gortex \
    && curl -fsSL "${BASE_URL}/gortex_linux_amd64.tar.gz" -o /tmp/gortex/gortex_linux_amd64.tar.gz \
    && curl -fsSL "${BASE_URL}/checksums.txt" -o /tmp/gortex/checksums.txt \
    && (cd /tmp/gortex \
         && grep -E '^[0-9a-f]{64}[[:space:]]+gortex_linux_amd64\.tar\.gz$' checksums.txt > checksum.line \
         && test "$(wc -l < checksum.line)" -eq 1 \
         && sha256sum -c checksum.line) \
    && tar -xzf /tmp/gortex/gortex_linux_amd64.tar.gz -C /tmp/gortex gortex \
    && install -m 0755 /tmp/gortex/gortex /usr/local/bin/gortex \
    && rm -rf /tmp/gortex \
    && test -x /usr/local/bin/gortex \
    && /usr/local/bin/gortex version

COPY kits/mixins/gortex/startup.sh /usr/local/bin/gortex-kit-startup
RUN chmod 0755 /usr/local/bin/gortex-kit-startup

FROM scratch
COPY --from=installer /usr/local/bin/gortex /usr/local/bin/gortex
COPY --from=installer /usr/local/bin/gortex-kit-startup /usr/local/bin/gortex-kit-startup
COPY kits/mixins/gortex/gortex.yaml /usr/share/sandbox/kit/gortex/kit.yaml
