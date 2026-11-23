#!/bin/sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
image=fleet-ui-builder:verify

docker build -f "$root/deploy/ui-builder/Dockerfile" -t "$image" "$root"

docker run --rm -v "$root/ui:/host-ui:ro" "$image" sh -c '
  set -e
  mkdir -p /tmp/manifest
  cp /host-ui/package.json /host-ui/package-lock.json /host-ui/.npmrc /tmp/manifest/
  (cd /tmp/manifest && sha256sum -c /home/node/ui-manifest.sha256)
  tar -C /host-ui --exclude=./node_modules --exclude=./build --exclude=./.svelte-kit \
    --exclude=./test-results --exclude=./playwright-report -cf - . | tar -C /src/ui -xf -
  npm run check
  npm run lint
  npm test
  npm run build
  npm run css:classes
'
