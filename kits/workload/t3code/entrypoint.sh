#!/usr/bin/env bash
set -euo pipefail

# Refresh PATH with every layered harness mixin directory.
if [ -r /etc/profile.d/osbx-harnesses.sh ]; then
  # shellcheck disable=SC1091
  . /etc/profile.d/osbx-harnesses.sh
fi

# Best-effort startup symlinks for any harness mixin binaries layered under /opt/harnesses
# so both login/non-login shells and minimal-PATH subprocesses discover them automatically.
link_harness_bins() {
  local local_bin="${HOME:-/home/agent}/.local/bin"
  local can_sudo=0
  mkdir -p "${local_bin}" 2>/dev/null || true
  if [ -w /usr/local/bin ]; then
    can_sudo=2
  elif command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
    can_sudo=1
  fi

  local dir bin name
  shopt -s nullglob
  for dir in /opt/harnesses/*/node_modules/.bin /opt/harnesses/*/bin; do
    [ -d "${dir}" ] || continue
    for bin in "${dir}"/*; do
      [ -x "${bin}" ] && [ ! -d "${bin}" ] || continue
      name="$(basename "${bin}")"
      if [ ! -e "${local_bin}/${name}" ] || [ -L "${local_bin}/${name}" ]; then
        ln -sf "${bin}" "${local_bin}/${name}" 2>/dev/null || true
      fi
      if [ ! -e "/usr/local/bin/${name}" ]; then
        if [ "${can_sudo}" -eq 2 ]; then
          ln -s "${bin}" "/usr/local/bin/${name}" 2>/dev/null || true
        elif [ "${can_sudo}" -eq 1 ]; then
          sudo -n ln -s "${bin}" "/usr/local/bin/${name}" 2>/dev/null || true
        fi
      fi
    done
  done
  shopt -u nullglob
}

link_harness_bins

export T3CODE_HOME="${T3CODE_HOME:-/home/agent/.t3}"
export T3CODE_PORT="${T3CODE_PORT:-3773}"
export T3CODE_HOST="${T3CODE_HOST:-127.0.0.1}"
export T3CODE_NO_BROWSER="${T3CODE_NO_BROWSER:-true}"

mkdir -p "${T3CODE_HOME}"
chmod 0700 "${T3CODE_HOME}" 2>/dev/null || true

SERVER_PID=""
READY_PID=""

cleanup() {
  local sig="$1"
  if [ -n "${READY_PID}" ] && kill -0 "${READY_PID}" 2>/dev/null; then
    kill "${READY_PID}" 2>/dev/null || true
    wait "${READY_PID}" 2>/dev/null || true
  fi
  if [ -n "${SERVER_PID}" ] && kill -0 "${SERVER_PID}" 2>/dev/null; then
    kill "-${sig}" "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
}

trap 'cleanup TERM; exit 143' TERM
trap 'cleanup INT; exit 130' INT
trap 'cleanup HUP; exit 129' HUP

t3 serve --base-dir "${T3CODE_HOME}" "$@" &
SERVER_PID=$!

# Wait in the background for HTTP readiness, then print the local URL and a pairing link/code.
(
  probe_host="${T3CODE_HOST}"
  case "${probe_host}" in
    0.0.0.0|::|"*"|"") probe_host="127.0.0.1" ;;
  esac
  runtime_file="${T3CODE_HOME}/userdata/server-runtime.json"
  probe_port="${T3CODE_PORT}"
  ready=0

  for _ in $(seq 1 120); do
    if ! kill -0 "${SERVER_PID}" 2>/dev/null; then
      exit 0
    fi
    if [ -r "${runtime_file}" ]; then
      detected_port="$(jq -r '.port // empty' "${runtime_file}" 2>/dev/null || true)"
      if [ -n "${detected_port}" ]; then
        probe_port="${detected_port}"
      fi
      if curl -fsS --max-time 1 "http://${probe_host}:${probe_port}/health" >/dev/null 2>&1 \
        || curl -fsS --max-time 1 "http://${probe_host}:${probe_port}/" >/dev/null 2>&1; then
        ready=1
        break
      fi
    fi
    sleep 0.5
  done

  if [ "${ready}" -eq 1 ] && kill -0 "${SERVER_PID}" 2>/dev/null; then
    # Allow t3 serve's own startup banner to flush before printing pairing instructions.
    sleep 1
    if ! kill -0 "${SERVER_PID}" 2>/dev/null; then
      exit 0
    fi
    local_url="$(jq -r '.origin // empty' "${runtime_file}" 2>/dev/null || true)"
    [ -n "${local_url}" ] || local_url="http://${probe_host}:${probe_port}"
    printf '\n=== T3 Code ready ===\n'
    printf 'Local URL: %s\n' "${local_url}"
    if [ -n "${SANDBOX_NAME:-}" ]; then
      printf 'Host port forwarding: run `osbx ports %s` on the host to view the forwarded loopback URL.\n' "${SANDBOX_NAME}"
    fi
    t3 pair --base-dir "${T3CODE_HOME}" || true
  fi
) &
READY_PID=$!

status=0
wait "${SERVER_PID}" || status=$?
if [ -n "${READY_PID}" ] && kill -0 "${READY_PID}" 2>/dev/null; then
  kill "${READY_PID}" 2>/dev/null || true
  wait "${READY_PID}" 2>/dev/null || true
fi
exit "${status}"
