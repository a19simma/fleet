#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dockerfile=$here/image/Dockerfile
work=$(mktemp -d)
digest=$(printf 'b%.0s' $(seq 1 64))
ref="harbor.example.com/fleet/fleet-box-base@sha256:$digest"

if [ "$(grep -c '^ARG BASE_IMAGE=' "$dockerfile")" -ne 1 ]; then
  echo "Dockerfile needs exactly one ARG BASE_IMAGE line" >&2
  exit 1
fi
if ! grep -Eqx 'ARG BASE_IMAGE=[a-z0-9._/:-]+@sha256:[0-9a-f]{64}' "$dockerfile"; then
  echo "ARG BASE_IMAGE is not digest-pinned" >&2
  exit 1
fi
grep -qx 'FROM ${BASE_IMAGE}' "$dockerfile"

cp "$dockerfile" "$work/Dockerfile"
sh "$here/pin-base-image.sh" "$ref" "$work/Dockerfile"
grep -qx "ARG BASE_IMAGE=$ref" "$work/Dockerfile"
diff "$dockerfile" "$work/Dockerfile" | grep -c '^>' | grep -qx 1

for bad in "harbor.example.com/fleet/fleet-box-base:1.0.0" "repo@sha256:abc" "repo@sha256:$digest extra"; do
  if sh "$here/pin-base-image.sh" "$bad" "$work/Dockerfile" 2>/dev/null; then
    echo "pin-base-image accepted $bad" >&2
    exit 1
  fi
done

echo "pin-base-image: ok"
