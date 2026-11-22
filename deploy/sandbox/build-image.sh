#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
TAG=${1:?usage: build-image.sh <tag> [--push]}
IMAGE=harbor.simonmalm.com/fleet/fleet-box:${TAG}
STAMP=$(date +%Y%m%d-%H%M%S)
CTX=$(mktemp -d "${TMPDIR:-/tmp}/fleet-box-ctx-$STAMP.XXXXXX")
META=$CTX/metadata.json

mkdir -p "$CTX/deploy"
DOCKER_BUILDKIT=1 docker build -f "$ROOT/deploy/sandbox/Dockerfile.fleetd" --output "type=local,dest=$CTX" "$ROOT"

cp -R "$ROOT/deploy/sysusers.d" "$ROOT/deploy/tmpfiles.d" "$ROOT/deploy/polkit" "$CTX/deploy/"
cp "$ROOT"/deploy/fleet-agent@.service "$ROOT"/deploy/fleet-env@.service "$ROOT"/deploy/fleet-tool-install@.service \
   "$ROOT"/deploy/fleetd-systemd.service "$ROOT"/deploy/managed-settings.json "$CTX/deploy/"
cp "$ROOT/deploy/box/config.toml" "$CTX/deploy/box-config.toml"
cp "$ROOT"/deploy/sandbox/image/* "$CTX/"

if [ "${2:-}" = "--push" ]; then
  docker buildx build --platform linux/amd64 -t "$IMAGE" -f "$CTX/Dockerfile" "$CTX" \
    --build-arg "BOX_SERVER_URL=${BOX_SERVER_URL:-}" \
    --build-arg "BOX_ENROL_URL=${BOX_ENROL_URL:-}" \
    --metadata-file "$META" --push
  digest=$(sed -n 's/.*"containerimage.digest": *"\(sha256:[0-9a-f]\{64\}\)".*/\1/p' "$META")
  [ -n "$digest" ] || { echo "no image digest in $META" >&2; exit 1; }
  ref="harbor.simonmalm.com/fleet/fleet-box@$digest"
  echo "pushed $IMAGE"
  echo "$ref"
  if [ -n "${BOX_IMAGE_REF_FILE:-}" ]; then
    printf '%s\n' "$ref" >"$BOX_IMAGE_REF_FILE"
  fi
else
  docker buildx build --platform linux/amd64 -t "$IMAGE" -f "$CTX/Dockerfile" "$CTX" \
    --build-arg "BOX_SERVER_URL=${BOX_SERVER_URL:-}" \
    --build-arg "BOX_ENROL_URL=${BOX_ENROL_URL:-}" \
    --load
  echo "built $IMAGE (context $CTX)"
fi
