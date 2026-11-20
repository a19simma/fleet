#!/usr/bin/env bash
set -euo pipefail

BASE=/var/lib/fleet-box
SCRATCH_SIZE=8G
HOME_SIZE=2G
SLOTS=10

if [ "$#" -ne 2 ]; then
  echo "usage: sudo bash reset-slot.sh <home|scratch> <n>" >&2
  exit 1
fi
if [ "$(id -u)" -ne 0 ]; then
  echo "run as root" >&2
  exit 1
fi

kind=$1
n=$2

if ! [[ "$n" =~ ^[0-9]{1,3}$ ]] || [ "$((10#$n))" -ge "$SLOTS" ]; then
  echo "n must be a slot number below $SLOTS" >&2
  exit 1
fi
n=$((10#$n))

case "$kind" in
  home) img=$BASE/home-img/$n.img; size=$HOME_SIZE ;;
  scratch) img=$BASE/scratch/$n.img; size=$SCRATCH_SIZE ;;
  *) echo "kind must be home or scratch" >&2; exit 1 ;;
esac

pv=fleet-box-$kind-$n
unit=fleet-box-$kind-$n.service
echo "resetting $pv: image $img, unit $unit"

[ -f "$img" ] || { echo "image missing" >&2; exit 1; }

require_released() {
  local phase claim
  phase=$(kubectl get pv "$pv" -o jsonpath='{.status.phase}')
  claim=$(kubectl get pv "$pv" -o jsonpath='{.spec.claimRef.name}')
  case "$phase" in
    Released | Failed) ;;
    *) echo "$pv is $phase, refusing: only Released or Failed" >&2; exit 1 ;;
  esac
  if [ -z "$claim" ]; then
    echo "$pv has no claimRef, refusing" >&2
    exit 1
  fi
}

require_released
systemctl stop "$unit"
require_released
truncate -s 0 "$img"
truncate -s "$size" "$img"
systemctl start "$unit"

if [ "$kind" = "home" ]; then
  rc=0
  blkid -p "/dev/loop$((40 + n))" >/dev/null 2>&1 || rc=$?
  [ "$rc" -eq 0 ] || { echo "home slot not formatted, claimRef kept" >&2; exit 1; }
fi

kubectl patch pv "$pv" --type=merge -p '{"spec":{"claimRef":null}}'
echo "$pv reset"
