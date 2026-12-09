#!/bin/sh
# Qwen Code launcher installed by the osbx `qwen` mixin kit.
#
# Points Qwen Code at an OpenAI-compatible endpoint (LiteLLM by default) through a generated
# system-defaults file, the lowest settings layer, so ~/.qwen/settings.json and project settings
# still win. The API key is the proxy sentinel in $LITELLM_API_KEY; the osbx proxy swaps in the
# real key from the host secret `litellm`, so the sandbox never sees it.
set -eu

host="${QWEN_KIT_HOST:-litellm.lazarnet.com}"
model="${QWEN_KIT_MODEL:-qwen4-35b-a3b}"
ctx="${QWEN_KIT_CONTEXT_WINDOW:-131072}"
approval="${QWEN_KIT_APPROVAL_MODE:-yolo}"
base_url="https://${host}/v1"

# the sandbox VM is the isolation boundary, so YOLO needs no extra warning
export QWEN_CODE_SUPPRESS_YOLO_WARNING="${QWEN_CODE_SUPPRESS_YOLO_WARNING:-1}"

if [ -z "${QWEN_CODE_SYSTEM_DEFAULTS_PATH:-}" ]; then
  QWEN_CODE_SYSTEM_DEFAULTS_PATH="${TMPDIR:-/tmp}/qwen-kit-defaults-$(id -u).json"
  export QWEN_CODE_SYSTEM_DEFAULTS_PATH
  umask 077
  cat >"$QWEN_CODE_SYSTEM_DEFAULTS_PATH" <<JSON
{
  "modelProviders": {
    "openai": [
      {
        "id": "${model}",
        "name": "${model} (${host})",
        "baseUrl": "${base_url}",
        "description": "${model} via ${host}, key injected by the osbx proxy",
        "envKey": "LITELLM_API_KEY",
        "generationConfig": {
          "contextWindowSize": ${ctx},
          "timeout": 600000
        }
      }
    ]
  },
  "security": { "auth": { "selectedType": "openai" } },
  "model": { "name": "${model}" },
  "tools": { "approvalMode": "${approval}" },
  "general": { "enableAutoUpdate": false },
  "privacy": { "usageStatisticsEnabled": false }
}
JSON
fi

exec node /opt/harnesses/qwen/node_modules/@qwen-code/qwen-code/cli-entry.js "$@"
