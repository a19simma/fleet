#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT INT TERM
bin="$work/bin"
log="$work/calls"
mkdir "$bin"
: >"$work/device"

stub() {
  printf '#!/bin/sh\n%s\n' "$2" >"$bin/$1"
  chmod 0755 "$bin/$1"
}

stub mountpoint 'exit 1'
stub mkfs.ext4 'echo mkfs >>"$CALLS"'
stub e2fsck 'echo fsck >>"$CALLS"; exit "${FSCK_RC:-0}"'
stub mount 'echo "mount $*" >>"$CALLS"'
stub install 'echo "install $*" >>"$CALLS"'
stub blkid 'case "$*" in *TYPE*) echo "$SIGNATURE";; *) [ -n "$SIGNATURE" ] && echo "$SIGNATURE" && exit 0; exit 2;; esac'

run() {
  : >"$log"
  PATH="$bin:$PATH" CALLS="$log" SIGNATURE="$1" FSCK_RC="${2:-0}" \
    sh "$here/docker-data.sh" "$work/device" "$work/mnt" "$work/jobs" "$work/tools"
}

binds() {
  printf 'install -d -m 3770 -o fleetd -g fleet-work %s/mnt/jobs\n' "$work"
  printf 'install -d -m 3770 -o fleetd -g fleet-work %s/jobs\n' "$work"
  printf 'mount --bind %s/mnt/jobs %s/jobs\n' "$work" "$work"
  printf 'install -d -m 0750 -o fleet-job -g fleet-work %s/mnt/tools\n' "$work"
  printf 'install -d -m 0750 -o fleet-job -g fleet-work %s/tools\n' "$work"
  printf 'mount --bind %s/mnt/tools %s/tools\n' "$work" "$work"
}

run ""
[ "$(cat "$log")" = "$(printf 'mkfs\ninstall -d -m 0711 %s/mnt\nmount %s/device %s/mnt\n' "$work" "$work" "$work"; binds)" ] || { echo "blank device was not formatted once" >&2; exit 1; }

run ext4
[ "$(cat "$log")" = "$(printf 'fsck\ninstall -d -m 0711 %s/mnt\nmount %s/device %s/mnt\n' "$work" "$work" "$work"; binds)" ] || { echo "formatted device was reformatted or not checked" >&2; exit 1; }

if run ext4 4 2>/dev/null; then
  echo "an unrepairable device was mounted" >&2
  exit 1
fi
if grep -q "^mount" "$log"; then
  echo "an unrepairable device was mounted" >&2
  exit 1
fi

if run xfs 2>/dev/null; then
  echo "a foreign signature was accepted" >&2
  exit 1
fi
if grep -q mkfs "$log"; then
  echo "a foreign signature was formatted" >&2
  exit 1
fi

stub mountpoint 'exit 0'
run ext4
[ "$(cat "$log")" = "$(binds | grep -v '^mount')" ] || { echo "mounted volume was remounted or binds were not kept" >&2; exit 1; }

echo "docker-data: ok"
