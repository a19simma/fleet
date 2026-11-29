#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
stamp=$(date +%Y%m%d-%H%M%S)
work=$(mktemp -d "${TMPDIR:-/tmp}/test-build-image-$stamp.XXXXXX")
mkdir -p "$work/bin"
digest=$(printf 'b%.0s' $(seq 1 64))

cat >"$work/bin/docker" <<STUB
#!/bin/sh
echo "\$*" >>"$work/docker.log"
if [ "\$1" = push ]; then
  echo "buildcache: digest: sha256:$digest size: 1"
fi
STUB
chmod 0755 "$work/bin/docker"

PATH="$work/bin:$PATH" TMPDIR="$work" BOX_IMAGE_REF_FILE="$work/ref" \
  bash "$here/build-image.sh" 1.2.3-amd64 --push >"$work/out.log"

[ "$(cat "$work/ref")" = "harbor.simonmalm.com/fleet/fleet-box@sha256:$digest" ]
image_build=$(grep -- '-f .*/Dockerfile ' "$work/docker.log" | grep -v -- '--output')
printf '%s\n' "$image_build" | grep -q -- '--cache-from harbor.simonmalm.com/fleet/fleet-box:buildcache'
printf '%s\n' "$image_build" | grep -q -- 'BUILDKIT_INLINE_CACHE=1'
grep -q '^push harbor.simonmalm.com/fleet/fleet-box:1.2.3-amd64$' "$work/docker.log"
grep -q '^push harbor.simonmalm.com/fleet/fleet-box:buildcache$' "$work/docker.log"
grep -q 'image build finished at' "$work/out.log"

: >"$work/docker.log"
PATH="$work/bin:$PATH" TMPDIR="$work" bash "$here/build-image.sh" 1.2.3-amd64 >/dev/null
if grep -q -- '--cache-from' "$work/docker.log"; then
  echo "build-image used the cache without --push" >&2
  exit 1
fi

echo "build-image: ok"
