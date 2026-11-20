#!/bin/sh
set -eu
dev=/dev/docker-data
[ -b "$dev" ] || { echo "docker-data: $dev is not a block device" >&2; exit 1; }
blkid "$dev" >/dev/null 2>&1 || mkfs.ext4 -q -L docker-data "$dev"
install -d -m 0711 /var/lib/docker
mountpoint -q /var/lib/docker || mount "$dev" /var/lib/docker
