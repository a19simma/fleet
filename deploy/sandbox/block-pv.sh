#!/usr/bin/env bash
set -euo pipefail

SIZE=${1:-60G}
IMG=/var/lib/fleet-box/docker.img
DEV=/dev/loop20

if [ "$(id -u)" -ne 0 ]; then
  echo "run as root: sudo bash block-pv.sh [size]" >&2
  exit 1
fi

install -d -m 0755 /var/lib/fleet-box
[ -e "$IMG" ] || truncate -s "$SIZE" "$IMG"

cat >/etc/systemd/system/fleet-box-loop.service <<UNIT
[Unit]
Description=Attach the fleet box docker volume to $DEV
DefaultDependencies=no
Before=k3s-agent.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=-/sbin/mknod $DEV b 7 20
ExecStart=/bin/sh -c 'losetup $DEV | grep -q $IMG || losetup $DEV $IMG'
ExecStop=/sbin/losetup -d $DEV

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now fleet-box-loop.service
losetup $DEV
