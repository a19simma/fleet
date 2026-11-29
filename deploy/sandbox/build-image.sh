#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
TAG=${1:?usage: build-image.sh <tag> [--push]}
ARCH=${BOX_ARCH:-amd64}
case "$ARCH" in
  amd64) IMAGE=harbor.simonmalm.com/fleet/fleet-box:${TAG} ;;
  arm64) IMAGE=harbor.simonmalm.com/fleet/fleet-box:${TAG}-arm64 ;;
  *) echo "unsupported BOX_ARCH $ARCH" >&2; exit 1 ;;
esac
if [ "$ARCH" != amd64 ] && [ "${2:-}" = "--push" ]; then
  echo "only the amd64 image is pushed" >&2
  exit 1
fi
BUILD_ARGS=(--build-arg "TARGETARCH=$ARCH")
[ -n "${BASE_IMAGE:-}" ] && BUILD_ARGS+=(--build-arg "BASE_IMAGE=$BASE_IMAGE")
[ -n "${DOCKER_SHA256_ARM64:-}" ] && BUILD_ARGS+=(--build-arg "DOCKER_SHA256_ARM64=$DOCKER_SHA256_ARM64")
CACHE_IMAGE=${BOX_CACHE_IMAGE:-harbor.simonmalm.com/fleet/fleet-box:buildcache}
phase() { echo "build-image: $1 finished at ${SECONDS}s"; }
STAMP=$(date +%Y%m%d-%H%M%S)
CTX=$(mktemp -d "${TMPDIR:-/tmp}/fleet-box-ctx-$STAMP.XXXXXX")
META=$CTX/metadata.json

mkdir -p "$CTX/deploy"
DOCKER_BUILDKIT=1 docker build --build-arg "TARGETARCH=$ARCH" -f "$ROOT/deploy/sandbox/Dockerfile.fleetd" --output "type=local,dest=$CTX" "$ROOT"
phase "fleetd build"

cp -R "$ROOT/deploy/sysusers.d" "$ROOT/deploy/tmpfiles.d" "$ROOT/deploy/polkit" "$CTX/deploy/"
cp "$ROOT"/deploy/fleet-agent@.service "$ROOT"/deploy/fleet-env@.service "$ROOT"/deploy/fleet-tool-install@.service \
   "$ROOT"/deploy/fleetd-systemd.service "$ROOT"/deploy/managed-settings.json "$CTX/deploy/"
cp "$ROOT/deploy/box/config.toml" "$CTX/deploy/box-config.toml"
cp "$ROOT"/deploy/sandbox/image/* "$CTX/"

if [ "${2:-}" = "--push" ]; then
  DOCKER_BUILDKIT=1 docker build --platform "linux/$ARCH" "${BUILD_ARGS[@]}" \
    --build-arg BUILDKIT_INLINE_CACHE=1 --cache-from "$CACHE_IMAGE" \
    -t "$IMAGE" -t "$CACHE_IMAGE" -f "$CTX/Dockerfile" "$CTX"
  phase "image build"
  docker push "$IMAGE" | tee "$META"
  phase "image push"
  digest=$(sed -n 's/.*digest: *\(sha256:[0-9a-f]\{64\}\).*/\1/p' "$META" | tail -n 1)
  [ -n "$digest" ] || { echo "no image digest in $META" >&2; exit 1; }
  ref="harbor.simonmalm.com/fleet/fleet-box@$digest"
  docker push "$CACHE_IMAGE" >/dev/null || echo "build-image: cache tag not pushed" >&2
  phase "cache push"
  echo "pushed $IMAGE"
  echo "$ref"
  if [ -n "${BOX_IMAGE_REF_FILE:-}" ]; then
    printf '%s\n' "$ref" >"$BOX_IMAGE_REF_FILE"
  fi
else
  DOCKER_BUILDKIT=1 docker build --platform "linux/$ARCH" "${BUILD_ARGS[@]}" -t "$IMAGE" -f "$CTX/Dockerfile" "$CTX"
  echo "built $IMAGE (context $CTX)"
fi
