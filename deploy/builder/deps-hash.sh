#!/bin/sh
set -eu

root=${1:-$(cd "$(dirname "$0")/../.." && pwd)}
here=$root/deploy/builder

{
  cat "$here/Dockerfile" "$here/skeleton.sh"
  awk -v RS= -v ORS='\n\n' '/\nsource = /' "$root/Cargo.lock"
} | sha256sum | cut -c1-16
