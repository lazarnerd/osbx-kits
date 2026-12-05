# Build context: repository root (`docker build -f kits/workload/t3code/t3code.dockerfile .`)
#
# Installs the official T3 Code CLI release archive (`t3-<ver>-linux-<arch>.tar.gz`)
# verified against the release SHA256SUMS, layered on the standard Ubuntu 24.04 +
# Node.js 22 osbx workload environment with automatic harness mixin discovery.

FROM ubuntu:24.04 AS t3_downloader
ENV DEBIAN_FRONTEND=noninteractive
ARG T3CODE_VERSION=0.1.13

RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends ca-certificates curl jq tar \
    && rm -rf /var/lib/apt/lists/* \
    && arch="$(dpkg --print-architecture)" \
    && case "$arch" in \
         amd64) t3_arch="x64" ;; \
         arm64) t3_arch="arm64" ;; \
         *) echo "unsupported architecture: $arch" >&2; exit 1 ;; \
       esac \
    && version="${T3CODE_VERSION#v}" \
    && if [ "$version" = "latest" ] || [ -z "$version" ]; then \
         version="$(curl -fsSL -H 'Accept: application/json' \
           https://github.com/pingdotgg/t3code/releases/latest \
           | jq -r '.tag_name' | sed 's/^v//')"; \
       fi \
    && test -n "$version" \
    && base_url="https://github.com/pingdotgg/t3code/releases/download/v${version}" \
    && archive="t3-${version}-linux-${t3_arch}.tar.gz" \
    && curl -fsSL -o /tmp/SHA256SUMS "${base_url}/SHA256SUMS" \
    && expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' /tmp/SHA256SUMS)" \
    && test -n "$expected" \
    && curl -fsSL -o "/tmp/${archive}" "${base_url}/${archive}" \
    && printf '%s  %s\n' "$expected" "/tmp/${archive}" | sha256sum -c - \
    && mkdir -p /opt/t3code \
    && tar -xzf "/tmp/${archive}" -C /opt/t3code --strip-components=1 \
    && rm -f "/tmp/${archive}" /tmp/SHA256SUMS \
    && test -x /opt/t3code/t3 \
    && /opt/t3code/t3 --version

# Bundle Node.js 22 runtime so Node-based harness mixins (claude, codex, gemini, opencode)
# run cleanly on Ubuntu 24.04 without requiring each mixin to duplicate Node.
FROM node:22-bookworm-slim AS node_runtime

FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends \
       bash ca-certificates curl fd-find git jq less locales \
       openssh-client python3 python3-pip ripgrep sudo unzip xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf /usr/bin/fdfind /usr/local/bin/fd \
    && locale-gen en_US.UTF-8

COPY --from=node_runtime /usr/local/bin/node /usr/local/bin/node
COPY --from=node_runtime /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -sf /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -sf /usr/local/lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx

RUN userdel -r ubuntu 2>/dev/null || true \
    && groupdel ubuntu 2>/dev/null || true \
    && useradd -m -u 1000 -s /bin/bash -G sudo agent \
    && echo 'agent ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/agent \
    && chmod 0440 /etc/sudoers.d/agent

# Official T3 Code bundle (binary + client web assets + bundled libs/helpers).
# Exec by absolute path (matching official install.sh) so argv[0] resolves inside /opt/t3code.
COPY --from=t3_downloader /opt/t3code /opt/t3code
RUN printf '#!/bin/sh\nexec /opt/t3code/t3 "$@"\n' > /usr/local/bin/t3 \
    && chmod 0755 /usr/local/bin/t3 \
    && /usr/local/bin/t3 --version

COPY kits/workload/t3code/t3code.yaml /usr/share/sandbox/kit/t3code/kit.yaml
COPY --chmod=0755 kits/workload/t3code/entrypoint.sh /usr/local/bin/t3code-entrypoint.sh

# Dynamic PATH profile for all login shells (/etc/profile.d), interactive bash shells
# (/etc/bash.bashrc, ~/.bashrc), and sbx@1 non-login shells (/etc/sandbox-persistent.sh).
RUN cat <<'EOF' > /etc/profile.d/osbx-harnesses.sh
# Ensure all osbx harness mixin binaries are discoverable on PATH.
_osbx_add_path() {
  case ":${PATH:-}:" in
    *":$1:"*) ;;
    *) PATH="$1${PATH:+:$PATH}" ;;
  esac
}
if [ -d /opt/harnesses ]; then
  for _osbx_dir in /opt/harnesses/*/node_modules/.bin /opt/harnesses/*/bin; do
    if [ -d "$_osbx_dir" ]; then
      _osbx_add_path "$_osbx_dir"
    fi
  done
  unset _osbx_dir
fi
if [ -d "${HOME:-/home/agent}/.local/bin" ]; then
  _osbx_add_path "${HOME:-/home/agent}/.local/bin"
fi
unset -f _osbx_add_path
export PATH
EOF
RUN chmod 0644 /etc/profile.d/osbx-harnesses.sh \
    && printf '\n[ -r /etc/profile.d/osbx-harnesses.sh ] && . /etc/profile.d/osbx-harnesses.sh\n' >> /etc/bash.bashrc \
    && printf '\n[ -r /etc/profile.d/osbx-harnesses.sh ] && . /etc/profile.d/osbx-harnesses.sh\n' >> /home/agent/.bashrc \
    && printf '#!/bin/sh\n[ -r /etc/profile.d/osbx-harnesses.sh ] && . /etc/profile.d/osbx-harnesses.sh\n' > /etc/sandbox-persistent.sh \
    && chown agent:agent /etc/sandbox-persistent.sh \
    && chmod 0644 /etc/sandbox-persistent.sh

RUN mkdir -p /etc/relay/harnesses.d /opt/harnesses /workspace \
       /home/agent/.t3 \
       /home/agent/.local/bin \
       /home/agent/.local/share/relay \
       /home/agent/.local/share/relay-accounts \
       /home/agent/.local/share/opencode \
       /home/agent/.claude \
       /home/agent/.codex \
       /home/agent/.gemini \
       /home/agent/.cargo \
       /home/agent/.cache/sccache \
    && chmod 0700 /home/agent/.t3 \
    && chown -R agent:agent /home/agent /workspace

ENV LANG=en_US.UTF-8 \
    TERM=xterm-256color \
    T3CODE_HOME=/home/agent/.t3 \
    T3CODE_PORT=3773 \
    T3CODE_HOST=127.0.0.1 \
    T3CODE_NO_BROWSER=true \
    CLAUDE_CONFIG_DIR=/home/agent/.claude \
    PATH="/opt/harnesses/claude/node_modules/.bin:/opt/harnesses/codex/node_modules/.bin:/opt/harnesses/gemini/node_modules/.bin:/opt/harnesses/opencode/node_modules/.bin:/opt/harnesses/agy/bin:/home/agent/.local/bin:/usr/local/bin:/usr/bin:/bin"

EXPOSE 3773

USER agent
WORKDIR /workspace
ENTRYPOINT ["/usr/local/bin/t3code-entrypoint.sh"]
