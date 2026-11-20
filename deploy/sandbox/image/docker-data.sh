#!/bin/sh
set -eu
dev=/dev/docker-data
[ -b "$dev" ] || { echo "docker-data: $dev is not a block device" >&2; exit 1; }
if ! mountpoint -q /var/lib/docker; then
  mkfs.ext4 -q -F -L docker-data "$dev"
  install -d -m 0711 /var/lib/docker
  mount "$dev" /var/lib/docker
fi
