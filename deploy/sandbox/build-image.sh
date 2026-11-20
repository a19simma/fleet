#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
TAG=${1:?usage: build-image.sh <tag> [--push]}
IMAGE=harbor.simonmalm.com/fleet/fleet-box:${TAG}
TARGET=x86_64-unknown-linux-musl
CTX=${TMPDIR:-/tmp}/fleet-box-ctx-$(date +%Y%m%d-%H%M%S)

cargo zigbuild --release --locked -p fleetd --target "$TARGET" --manifest-path "$ROOT/Cargo.toml"

mkdir -p "$CTX/deploy"
cp -R "$ROOT/deploy/sysusers.d" "$ROOT/deploy/tmpfiles.d" "$ROOT/deploy/polkit" "$CTX/deploy/"
cp "$ROOT"/deploy/fleet-agent@.service "$ROOT"/deploy/fleet-env@.service "$ROOT"/deploy/fleet-tool-install@.service \
   "$ROOT"/deploy/fleetd-systemd.service "$ROOT"/deploy/managed-settings.json "$CTX/deploy/"
cp "$ROOT/deploy/box/config.toml" "$CTX/deploy/box-config.toml"
cp "$ROOT"/deploy/sandbox/image/* "$CTX/"
cp "$ROOT/target/$TARGET/release/fleetd" "$CTX/fleetd"

docker buildx build --platform linux/amd64 -t "$IMAGE" -f "$CTX/Dockerfile" "$CTX" \
  --build-arg "BOX_SERVER_URL=${BOX_SERVER_URL:-}" \
  --build-arg "BOX_ENROL_URL=${BOX_ENROL_URL:-}" \
  --build-arg "BOX_ALLOW_PLAINTEXT=${BOX_ALLOW_PLAINTEXT:-}" \
  --load
echo "built $IMAGE (context $CTX)"

if [ "${2:-}" = "--push" ]; then
  docker push "$IMAGE"
fi
