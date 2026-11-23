#!/bin/sh
set -eu

ref=${1:?usage: pin-base-image.sh <repo@sha256:digest> [Dockerfile]}
file=${2:-$(dirname "$0")/image/Dockerfile}

case $ref in
  *'
'*) echo "pin-base-image: not a digest-pinned reference" >&2; exit 1 ;;
esac
if ! printf '%s\n' "$ref" | grep -Eqx '[a-z0-9._/:-]+@sha256:[0-9a-f]{64}'; then
  echo "pin-base-image: not a digest-pinned reference" >&2
  exit 1
fi
if [ "$(grep -c '^ARG BASE_IMAGE=' "$file")" -ne 1 ]; then
  echo "pin-base-image: ARG BASE_IMAGE not found exactly once" >&2
  exit 1
fi

out=$(mktemp)
REF=$ref awk '/^ARG BASE_IMAGE=/ { print "ARG BASE_IMAGE=" ENVIRON["REF"]; next } { print }' "$file" >"$out"
cat "$out" >"$file"
rm -f "$out"

if ! grep -qx "ARG BASE_IMAGE=$ref" "$file"; then
  echo "pin-base-image: ARG line not updated" >&2
  exit 1
fi
