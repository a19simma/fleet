#!/bin/sh
set -eu
dev=${1:-/dev/docker-data}
mnt=${2:-/var/lib/docker}
[ -e "$dev" ] || { echo "docker-data: $dev is missing" >&2; exit 1; }
bind() {
  src=$1
  dst=$2
  mode=$3
  owner=$4
  group=$5
  install -d -m "$mode" -o "$owner" -g "$group" "$src"
  install -d -m "$mode" -o "$owner" -g "$group" "$dst"
  mountpoint -q "$dst" || mount --bind "$src" "$dst"
}
mount_docker() {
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
}
mountpoint -q "$mnt" || mount_docker
bind "$mnt/jobs" "${3:-/var/lib/fleet/jobs}" 3770 fleetd fleet-work
bind "$mnt/tools" "${4:-/var/lib/fleet/tools}" 0750 fleet-job fleet-work
