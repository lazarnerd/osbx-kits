#!/usr/bin/env bash
# flow-managed-launcher
set -euo pipefail

# Prepend coding harness mixin binaries so Flow discovers claude, codex, opencode,
# gemini, and agy regardless of the caller's PATH.
for _d in /opt/harnesses/*/bin /opt/harnesses/*/node_modules/.bin; do
  if [ -d "$_d" ]; then
    case ":${PATH:-}:" in
      *":$_d:"*) ;;
      *) PATH="$_d${PATH:+:$PATH}" ;;
    esac
  fi
done
export PATH

_home="${HOME:-/home/agent}"
export FLOW_RELEASE_HOME="${FLOW_RELEASE_HOME:-/opt/flow-brain}"
export FLOW_INSTANCE_HOME="${FLOW_INSTANCE_HOME:-${_home}/.flow/instance-home}"
export FLOW_AGENT_HOME="${FLOW_AGENT_HOME:-${_home}/.flow}"
export FLOW_AUTO_UPDATE="${FLOW_AUTO_UPDATE:-0}"
export LD_LIBRARY_PATH="/opt/flow-brain/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

exec /opt/flow-brain/current/runtime/bin/node \
  --disable-warning=ExperimentalWarning \
  /opt/flow-brain/current/scripts/flow-release.mjs \
  "$@"
