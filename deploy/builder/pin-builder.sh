#!/bin/sh
set -eu

kind=${1:?usage: pin-builder.sh <cargo|ui> <repo@sha256:digest> [repo root]}
ref=${2:?usage: pin-builder.sh <cargo|ui> <repo@sha256:digest> [repo root]}
root=${3:-$(cd "$(dirname "$0")/../.." && pwd)}

case $kind in
  cargo)
    arg=BUILDER_IMAGE
    files="Dockerfile.fleet-server Dockerfile.release deploy/sandbox/Dockerfile.fleetd"
    ;;
  ui)
    arg=UI_BUILDER_IMAGE
    files="Dockerfile.fleet-ui"
    ;;
  *) echo "pin-builder: kind must be cargo or ui" >&2; exit 1 ;;
esac

case $ref in
  *'
'*) echo "pin-builder: not a digest-pinned reference" >&2; exit 1 ;;
esac
if ! printf '%s\n' "$ref" | grep -Eqx '[a-z0-9._/:-]+@sha256:[0-9a-f]{64}'; then
  echo "pin-builder: not a digest-pinned reference" >&2
  exit 1
fi

for f in $files; do
  if [ "$(grep -c "^ARG $arg=" "$root/$f")" -ne 1 ]; then
    echo "pin-builder: ARG $arg not found exactly once in $f" >&2
    exit 1
  fi
done

for f in $files; do
  out=$(mktemp)
  ARG=$arg REF=$ref awk '
    index($0, "ARG " ENVIRON["ARG"] "=") == 1 { print "ARG " ENVIRON["ARG"] "=" ENVIRON["REF"]; next }
    { print }
  ' "$root/$f" >"$out"
  cat "$out" >"$root/$f"
  rm -f "$out"
  if ! grep -qx "ARG $arg=$ref" "$root/$f"; then
    echo "pin-builder: ARG line not updated in $f" >&2
    exit 1
  fi
done
