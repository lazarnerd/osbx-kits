#!/bin/sh
# Idempotent startup hook for the osbx Gortex mixin kit.
# 1. Drops to the `agent` user when invoked as root and `agent` exists.
# 2. Adds /opt/harnesses/* bin directories to PATH so `gortex install` detects installed harness mixins.
# 3. Starts the Gortex daemon detached on 127.0.0.1:7411 (unauthenticated loopback; forwarded via osbx port@1).
# 4. Runs user-level `gortex install --yes` honoring GORTEX_KIT_HOOK_MODE (never runs `gortex init`).
# 5. Tracks the sandbox workspace (`WORKSPACE_DIR` or `/workspace`) if present (non-fatal).
set -eu

if [ "$(id -u)" -eq 0 ] && id -u agent >/dev/null 2>&1; then
  agent_uid="$(id -u agent)"
  if [ "$agent_uid" -ne 0 ] && command -v su >/dev/null 2>&1; then
    agent_home="$(getent passwd agent 2>/dev/null | cut -d: -f6 || true)"
    [ -n "$agent_home" ] || agent_home="/home/agent"
    export HOME="$agent_home" USER="agent" LOGNAME="agent"
    exec su -m -s /bin/sh agent -c 'exec /usr/local/bin/gortex-kit-startup'
  fi
fi

if [ -z "${HOME:-}" ]; then
  HOME="$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6 || true)"
  [ -n "$HOME" ] || HOME="/root"
  export HOME
fi

for d in /usr/local/bin /usr/bin /bin /opt/harnesses/*/bin /opt/harnesses/*/node_modules/.bin; do
  if [ -d "$d" ]; then
    case ":${PATH:-}:" in
      *":$d:"*) ;;
      *) PATH="${PATH:+$PATH:}$d" ;;
    esac
  fi
done
export PATH

if ! command -v gortex >/dev/null 2>&1; then
  echo "gortex-kit-startup: gortex binary not found on PATH" >&2
  exit 0
fi

mkdir -p "$HOME/.gortex" 2>/dev/null || true

wait_daemon_ready() {
  i=0
  while [ "$i" -lt 30 ]; do
    if gortex daemon status >/dev/null 2>&1; then
      return 0
    fi
    i=$((i + 1))
    sleep 0.5
  done
  return 1
}

# Start daemon on loopback 127.0.0.1:7411 if not already running.
# osbx port@1 forwards host connections directly to guest 127.0.0.1:7411,
# so loopback binding avoids requiring --http-auth-token.
if ! gortex daemon status >/dev/null 2>&1; then
  if start_out="$(gortex daemon start --detach --http-addr 127.0.0.1:7411 2>&1)"; then
    wait_daemon_ready || echo "gortex-kit-startup: warning: gortex daemon did not become ready within 15s" >&2
  else
    case "$start_out" in
      *"already running"*)
        wait_daemon_ready || echo "gortex-kit-startup: warning: existing gortex daemon did not become ready within 15s" >&2
        ;;
      *)
        printf '%s\n' "$start_out" >&2
        echo "gortex-kit-startup: warning: failed to start gortex daemon on 127.0.0.1:7411" >&2
        ;;
    esac
  fi
fi

# User-level harness integration (never runs `gortex init` to avoid modifying git working trees).
hook_mode="${GORTEX_KIT_HOOK_MODE:-enrich}"
case "$hook_mode" in
  none)
    gortex install --yes --no-hooks \
      || echo "gortex-kit-startup: warning: gortex install --yes --no-hooks failed" >&2
    ;;
  enrich|deny|consult-unlock|nudge)
    gortex install --yes --hook-mode "$hook_mode" \
      || echo "gortex-kit-startup: warning: gortex install --yes --hook-mode $hook_mode failed" >&2
    ;;
  *)
    echo "gortex-kit-startup: warning: unknown GORTEX_KIT_HOOK_MODE='$hook_mode', falling back to 'enrich'" >&2
    gortex install --yes --hook-mode enrich \
      || echo "gortex-kit-startup: warning: gortex install --yes --hook-mode enrich failed" >&2
    ;;
esac

# Track workspace directory if present (non-fatal if not a git repo yet).
# Pass --loading-wait explicitly because non-TTY invocations default to 0s.
workspace="${WORKSPACE_DIR:-/workspace}"
if [ -d "$workspace" ]; then
  gortex track --loading-wait 30s "$workspace" \
    || echo "gortex-kit-startup: warning: gortex track '$workspace' failed (non-fatal)" >&2
elif [ -d /workspace ]; then
  gortex track --loading-wait 30s /workspace \
    || echo "gortex-kit-startup: warning: gortex track '/workspace' failed (non-fatal)" >&2
fi
