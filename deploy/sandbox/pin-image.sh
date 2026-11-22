#!/bin/sh
set -eu

ref=${1:?usage: pin-image.sh <repo@sha256:digest> [deployment.yaml]}
file=${2:-$(dirname "$0")/../../infra/deployment.yaml}

case $ref in
  *'
'*) echo "pin-image: not a digest-pinned reference" >&2; exit 1 ;;
esac
if ! printf '%s\n' "$ref" | grep -Eqx '[a-z0-9._/:-]+@sha256:[0-9a-f]{64}'; then
  echo "pin-image: not a digest-pinned reference" >&2
  exit 1
fi
if [ "$(grep -c -- '- name: FLEET_BOXES_IMAGE$' "$file")" -ne 1 ]; then
  echo "pin-image: FLEET_BOXES_IMAGE not found exactly once" >&2
  exit 1
fi

out=$(mktemp)
REF=$ref awk '
  pending && /^[[:space:]]+value:/ { sub(/value:.*/, "value: \"" ENVIRON["REF"] "\""); pending = 0 }
  /- name: FLEET_BOXES_IMAGE$/ { pending = 1 }
  { print }
' "$file" >"$out"
cat "$out" >"$file"
rm -f "$out"

if ! grep -q "value: \"$ref\"\$" "$file"; then
  echo "pin-image: value line not updated" >&2
  exit 1
fi
