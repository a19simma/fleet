#!/usr/bin/env bash
set -euo pipefail

BASE=/var/lib/fleet-box
SCRATCH_SIZE=8G
HOME_SIZE=2G
SCRATCH_FIRST=30
HOME_FIRST=40
SLOTS=10

if [ "$(id -u)" -ne 0 ]; then
  echo "run as root: sudo bash loop-pvs.sh" >&2
  exit 1
fi

install -d -m 0755 "$BASE" "$BASE/scratch" "$BASE/home-img" "$BASE/home"

n=0
while [ "$n" -lt "$SLOTS" ]; do
  sdev=/dev/loop$((SCRATCH_FIRST + n))
  simg=$BASE/scratch/$n.img
  hdev=/dev/loop$((HOME_FIRST + n))
  himg=$BASE/home-img/$n.img
  hdir=$BASE/home/$n

  [ -e "$simg" ] || truncate -s "$SCRATCH_SIZE" "$simg"
  [ -e "$himg" ] || truncate -s "$HOME_SIZE" "$himg"
  install -d -m 0755 "$hdir"

  cat >"/etc/systemd/system/fleet-box-scratch-$n.service" <<UNIT
[Unit]
Description=Attach fleet box scratch slot $n to $sdev
DefaultDependencies=no
Before=k3s-agent.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=-/sbin/mknod $sdev b 7 $((SCRATCH_FIRST + n))
ExecStart=/bin/sh -c 'losetup $sdev | grep -q $simg || losetup $sdev $simg'
ExecStop=/sbin/losetup -d $sdev

[Install]
WantedBy=multi-user.target
UNIT

  cat >"/etc/systemd/system/fleet-box-home-$n.service" <<UNIT
[Unit]
Description=Attach and mount fleet box home slot $n at $hdir
DefaultDependencies=no
Before=k3s-agent.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=-/sbin/mknod $hdev b 7 $((HOME_FIRST + n))
ExecStart=/bin/sh -c 'losetup $hdev | grep -q $himg || losetup $hdev $himg; blkid $hdev >/dev/null 2>&1 || mkfs.ext4 -q -L fleet-home-$n $hdev; mountpoint -q $hdir || mount $hdev $hdir'
ExecStop=/bin/sh -c 'umount $hdir; losetup -d $hdev'

[Install]
WantedBy=multi-user.target
UNIT

  n=$((n + 1))
done

systemctl daemon-reload

n=0
while [ "$n" -lt "$SLOTS" ]; do
  systemctl enable --now "fleet-box-scratch-$n.service" "fleet-box-home-$n.service"
  n=$((n + 1))
done

losetup -a | grep "$BASE"
