#!/usr/bin/env bash
set -euo pipefail

# Run Flow Brain completely isolated from t3code (~/.t3, port 3773):
#   - App/instance/agent state & embedding cache: /home/agent/.flow
#   - FalkorDB graph storage:                     /home/agent/.flow-brain
#   - HTTP UI & API listener:                     127.0.0.1:3774
export HOME="${HOME:-/home/agent}"
export FLOW_HOME="${FLOW_HOME:-${HOME}/.flow}"
export FLOW_RELEASE_HOME="${FLOW_RELEASE_HOME:-/opt/flow-brain}"
export FLOW_INSTANCE_HOME="${FLOW_INSTANCE_HOME:-${FLOW_HOME}/instance-home}"
export FLOW_AGENT_HOME="${FLOW_AGENT_HOME:-${FLOW_HOME}}"
export FLOW_AUTO_UPDATE="${FLOW_AUTO_UPDATE:-0}"
export LD_LIBRARY_PATH="/opt/flow-brain/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
FLOW_PORT="${FLOW_PORT:-3774}"

# Ensure loopback traffic bypasses the sandbox egress proxy if proxy env vars are set.
if [ -n "${HTTP_PROXY:-}${HTTPS_PROXY:-}${http_proxy:-}${https_proxy:-}" ]; then
  export NO_PROXY="${NO_PROXY:-localhost,127.0.0.1}"
  export no_proxy="${no_proxy:-$NO_PROXY}"
fi

# Prepend coding harness mixin binaries so Flow discovers installed harnesses.
for _d in /opt/harnesses/*/bin /opt/harnesses/*/node_modules/.bin; do
  if [ -d "$_d" ]; then
    case ":${PATH:-}:" in
      *":$_d:"*) ;;
      *) PATH="$_d${PATH:+:$PATH}" ;;
    esac
  fi
done
export PATH

MODEL_NAME="hf_ggml-org_embeddinggemma-300M-Q8_0.gguf"
MODEL_SRC="/opt/flow-brain/models/${MODEL_NAME}"
MODEL_DIR="${FLOW_HOME}/userdata/brain/models"
MODEL_DST="${MODEL_DIR}/${MODEL_NAME}"
INSTANCE_DIR="${FLOW_INSTANCE_HOME}/instances/primary"
PORT_FILE="${INSTANCE_DIR}/release-port.json"

mkdir -p -m 0700 \
  "$FLOW_HOME" \
  "${HOME}/.flow-brain" \
  "$MODEL_DIR" \
  "$INSTANCE_DIR"

# Seed the pre-baked EmbeddingGemma GGUF into the persisted host-mount cache if missing.
if [ -f "$MODEL_SRC" ] && [ ! -s "$MODEL_DST" ]; then
  tmp_model="${MODEL_DST}.tmp.$$"
  cp -f "$MODEL_SRC" "$tmp_model"
  chmod 0600 "$tmp_model"
  mv -f "$tmp_model" "$MODEL_DST"
fi

# Pin Flow's primary instance server port to 3774 so supervisor.mjs binds 127.0.0.1:3774
# instead of allocating a random ephemeral port (matches kit port@1 declaration).
if [ ! -f "$PORT_FILE" ]; then
  tmp_port="${PORT_FILE}.tmp.$$"
  (umask 077 && printf '{"port":%s}\n' "$FLOW_PORT" > "$tmp_port")
  mv -f "$tmp_port" "$PORT_FILE"
fi

# Start (or reuse) Flow's headless primary service on isolated home (/home/agent/.flow)
# and port 3774. Passing --home explicitly guarantees Flow never adopts ~/.t3.
/usr/local/bin/flow --home "$FLOW_HOME" --no-open

# Register Flow's machine-level hooks, MCP server, and skills for all coding harnesses
# (idempotent). Intentionally does NOT create or bind any Brain.
/usr/local/bin/flow setup --harness all
