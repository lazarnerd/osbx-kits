#!/usr/bin/env bash
# Build the workload kits (`relay`, `t3code`) and mixin kit OCI images locally.
#
# Usage:
#   ./scripts/build-kits.sh [--registry localhost/osbx-kits] [--tag 0.1.0] [--push] [KIT...]
#
# Kits named `*-windows` are windows/amd64 images for Windows sandboxes. They are built with
# buildx (any host, no Windows needed) and must be pushed (`--push`): a Linux Docker engine cannot
# load Windows images, and osbx pulls them from the registry itself.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
REGISTRY="ghcr.io/lazarnerd/osbx-kits"
TAG="latest"
PUSH=0
TARGETS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --registry) REGISTRY="${2:?--registry needs a value}"; shift ;;
    --tag)      TAG="${2:?--tag needs a value}"; shift ;;
    --push)     PUSH=1 ;;
    -h|--help)  sed -n '2,10p' "$0"; exit 0 ;;
    *)          TARGETS+=("$1") ;;
  esac
  shift
done

if [ "${#TARGETS[@]}" -eq 0 ]; then
  TARGETS=(relay t3code claude codex gemini opencode agy qwen gh flow-brain gortex)
  if [ "$PUSH" = 1 ]; then
    TARGETS+=(gh-windows)
  fi
fi

cd "$ROOT"
for name in "${TARGETS[@]}"; do
  case "$name" in
    relay|t3code)
      df="kits/workload/${name}/${name}.dockerfile"
      ;;
    *)
      df="kits/mixins/${name}/${name}.dockerfile"
      ;;
  esac
  echo "==> building ${REGISTRY}/${name}:${TAG} (${df})"
  case "$name" in
    *-windows)
      if [ "$PUSH" != 1 ]; then
        echo "error: ${name} is a windows/amd64 image; build it with --push" >&2
        exit 1
      fi
      docker buildx build --platform windows/amd64 -f "$df" -t "${REGISTRY}/${name}:${TAG}" --push .
      ;;
    *)
      docker build -f "$df" -t "${REGISTRY}/${name}:${TAG}" .
      if [ "$PUSH" = 1 ]; then
        docker push "${REGISTRY}/${name}:${TAG}"
      fi
      ;;
  esac
done
