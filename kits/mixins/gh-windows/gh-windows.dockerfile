# windows/amd64 OCI mixin for Windows sandboxes: the official gh.exe release, staged at C:\.
# Build on any host (no Windows needed):
#   docker buildx build --platform windows/amd64 -f kits/mixins/gh-windows/gh-windows.dockerfile .
# The download stage runs on the build host's own platform; only the final stage is windows/amd64.
FROM --platform=$BUILDPLATFORM alpine:3.22 AS download
ARG GH_VERSION=latest
RUN apk add --no-cache curl jq unzip \
    && if [ "$GH_VERSION" = latest ]; then \
         GH_VERSION=$(curl -fsSL https://api.github.com/repos/cli/cli/releases/latest | jq -r .tag_name | sed 's/^v//'); \
       fi \
    && curl -fsSL -o /tmp/gh.zip \
         "https://github.com/cli/cli/releases/download/v${GH_VERSION}/gh_${GH_VERSION}_windows_amd64.zip" \
    && mkdir -p /out && unzip -q /tmp/gh.zip -d /tmp/gh \
    && test -f /tmp/gh/bin/gh.exe \
    && mv /tmp/gh/bin /out/gh

FROM scratch
COPY --from=download ["/out/gh/", "/Program Files/GitHub CLI/"]
COPY kits/mixins/gh-windows/gh-windows.yaml /ProgramData/sandbox/kit/gh-windows/kit.yaml
