# Isolated OCI mixin overlay for the official GitHub CLI (`gh`).
FROM ubuntu:24.04 AS installer
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && mkdir -p -m 755 /etc/apt/keyrings \
    && curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
         -o /etc/apt/keyrings/githubcli-archive-keyring.gpg \
    && chmod go+r /etc/apt/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
         > /etc/apt/sources.list.d/github-cli.list \
    && apt-get update -qq \
    && apt-get install -y --no-install-recommends gh \
    && rm -rf /var/lib/apt/lists/* \
    && test -x /usr/bin/gh \
    && /usr/bin/gh --version

FROM scratch
COPY --from=installer /usr/bin/gh /usr/local/bin/gh
COPY kits/mixins/gh/gh.yaml /usr/share/sandbox/kit/gh/kit.yaml
