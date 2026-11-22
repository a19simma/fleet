#!/bin/sh
set -eu
dev=${1:-/dev/docker-data}
mnt=${2:-/var/lib/docker}
[ -e "$dev" ] || { echo "docker-data: $dev is missing" >&2; exit 1; }
if mountpoint -q "$mnt"; then
  exit 0
fi
rc=0
signature=$(blkid -p "$dev") || rc=$?
case $rc in
  0) fstype=$(blkid -p -o value -s TYPE "$dev" || true)
     if [ "$fstype" != ext4 ]; then
       echo "docker-data: $dev holds a foreign signature, not formatting" >&2
       exit 1
     fi
     rc=0
     e2fsck -p "$dev" >/dev/null || rc=$?
     if [ "$rc" -gt 1 ]; then
       echo "docker-data: fsck could not repair $dev" >&2
       exit 1
     fi ;;
  2) [ -z "$signature" ] || exit 1
     mkfs.ext4 -q -L docker-data "$dev" ;;
  *) echo "docker-data: could not probe $dev" >&2
     exit 1 ;;
esac
install -d -m 0711 "$mnt"
mount "$dev" "$mnt"
