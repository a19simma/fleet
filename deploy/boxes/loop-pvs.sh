#!/usr/bin/env bash
set -euo pipefail

BASE=/var/lib/fleet-box
HELPER=/usr/local/sbin/fleet-box-slot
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

cat >"$HELPER.tmp" <<'HELPER_EOF'
#!/bin/sh
set -eu

attach() {
  dev=$1
  img=$2
  [ -f "$img" ] || { echo "backing image missing" >&2; exit 1; }
  cur=$(losetup -nO BACK-FILE "$dev" 2>/dev/null || true)
  if [ -z "$cur" ]; then
    losetup "$dev" "$img"
  elif [ "$cur" != "$img" ]; then
    echo "loop device bound to another or deleted file" >&2
    exit 1
  fi
}

case "$1" in
  attach)
    attach "$2" "$3"
    ;;
  home-start)
    dev=$2
    img=$3
    dir=$4
    label=$5
    attach "$dev" "$img"
    rc=0
    blkid -p "$dev" >/dev/null 2>&1 || rc=$?
    case "$rc" in
      0) ;;
      2) mkfs.ext4 -q -L "$label" "$dev" ;;
      *) echo "blkid probe failed, refusing to format" >&2; exit 1 ;;
    esac
    mountpoint -q "$dir" || mount "$dev" "$dir"
    ;;
  home-stop)
    dev=$2
    dir=$3
    if mountpoint -q "$dir"; then
      umount "$dir"
    fi
    losetup -d "$dev"
    ;;
  *)
    echo "unknown action" >&2
    exit 1
    ;;
esac
HELPER_EOF
chmod 0755 "$HELPER.tmp"
mv "$HELPER.tmp" "$HELPER"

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
ExecStart=$HELPER attach $sdev $simg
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
ExecStart=$HELPER home-start $hdev $himg $hdir fleet-home-$n
ExecStop=$HELPER home-stop $hdev $hdir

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
