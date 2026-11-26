#!/bin/sh
set -u
umask 027
log=${1:-/var/log/fleet/boot.log}
enrol=${2:-/run/box-enrol}
group=${3:-fleet-log}
keep=1048576

have_group=0
getent group "$group" >/dev/null 2>&1 && have_group=1

mk() {
  if [ "$have_group" = 1 ]; then
    install -m "$1" -g "$group" "$2" "$3"
  else
    install -m "$1" "$2" "$3"
  fi
}

if [ "$have_group" = 1 ]; then
  install -d -m 0750 -g "$group" "$(dirname "$log")"
else
  install -d -m 0750 "$(dirname "$log")"
fi
[ -L "$log" ] && rm -f "$log"
[ -L "$log.tmp" ] && rm -f "$log.tmp"

if [ -f "$log" ]; then
  mk 0640 /dev/null "$log.tmp" && tail -c "$keep" "$log" >"$log.tmp" && mv "$log.tmp" "$log"
fi

[ -e "$log" ] || mk 0640 /dev/null "$log"
chmod 0640 "$log"
[ "$have_group" = 1 ] && chgrp -h "$group" "$log"

names() {
  sed -n 's/^Environment=//p' | tr ' ' '\n' | sed -n 's/=.*//p'
}

{
  echo "=== box-bootlog start $(date -u +%Y-%m-%dT%H:%M:%SZ) ==="
  echo "--- systemctl --failed"
  systemctl --failed --no-pager 2>&1
  echo "--- systemctl status fleetd"
  systemctl status fleetd --no-pager 2>&1
  echo "--- enrol token files (name and size only)"
  if [ -d "$enrol" ]; then
    for f in "$enrol"/*; do
      [ -f "$f" ] && echo "$(basename "$f") $(wc -c <"$f" | tr -d ' ') bytes"
    done
  else
    echo "no $enrol directory"
  fi
  echo "--- fleetd environment names"
  systemctl show fleetd -p Environment 2>&1 | names
  echo "--- fleet variables set in pid 1"
  tr '\0' '\n' </proc/1/environ 2>/dev/null | sed -n 's/=.*//p' \
    | grep -x -e FLEET_SERVER_URL -e FLEETD_MANAGED -e FLEETD_ENROL_URL
  echo "--- journal"
} >>"$log" 2>&1

exec journalctl -b -f -o short-precise --no-pager >>"$log" 2>&1
