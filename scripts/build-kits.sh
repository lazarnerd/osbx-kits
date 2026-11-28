#!/usr/bin/env bash
# Build the relay workload kit and all coding-harness mixin kit OCI images locally.
#
# Usage:
#   ./scripts/build-kits.sh [--registry localhost/osbx-kits] [--tag 0.1.0] [KIT...]
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
REGISTRY="ghcr.io/lazarnerd/osbx-kits"
TAG="latest"
TARGETS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --registry) REGISTRY="${2:?--registry needs a value}"; shift ;;
    --tag)      TAG="${2:?--tag needs a value}"; shift ;;
    -h|--help)  sed -n '2,6p' "$0"; exit 0 ;;
    *)          TARGETS+=("$1") ;;
  esac
  shift
done

if [ "${#TARGETS[@]}" -eq 0 ]; then
  TARGETS=(relay claude codex gemini opencode agy gh)
fi

cd "$ROOT"
for name in "${TARGETS[@]}"; do
  if [ "$name" = "relay" ]; then
    df="kits/workload/relay/relay.dockerfile"
  else
    df="kits/mixins/${name}/${name}.dockerfile"
  fi
  echo "==> building ${REGISTRY}/${name}:${TAG} (${df})"
  docker build -f "$df" -t "${REGISTRY}/${name}:${TAG}" .
done
