#!/bin/sh
set -eu

root=${1:-$(cd "$(dirname "$0")/../.." && pwd)}

cat "$root/deploy/ui-builder/Dockerfile" \
  "$root/ui/package.json" "$root/ui/package-lock.json" "$root/ui/.npmrc" \
  | sha256sum | cut -c1-16
