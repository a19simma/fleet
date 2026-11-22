#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
digest=$(printf 'a%.0s' $(seq 1 64))
ref="harbor.example.com/fleet/fleet-box@sha256:$digest"

cp "$here/../../infra/deployment.yaml" "$work/deployment.yaml"
sh "$here/pin-image.sh" "$ref" "$work/deployment.yaml"
grep -q "value: \"$ref\"\$" "$work/deployment.yaml"
diff "$here/../../infra/deployment.yaml" "$work/deployment.yaml" | grep -c '^>' | grep -qx 1

for bad in "harbor.example.com/fleet/fleet-box:1.0.0" "repo@sha256:abc" "repo@sha256:$digest extra"; do
  if sh "$here/pin-image.sh" "$bad" "$work/deployment.yaml" 2>/dev/null; then
    echo "pin-image accepted $bad" >&2
    exit 1
  fi
done

echo "pin-image: ok"
