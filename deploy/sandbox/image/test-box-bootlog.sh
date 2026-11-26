#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT INT TERM
bin="$work/bin"
mkdir "$bin" "$work/enrol"
log="$work/boot.log"

stub() {
  printf '#!/bin/sh\n%s\n' "$2" >"$bin/$1"
  chmod 0755 "$bin/$1"
}

stub systemctl 'case "$*" in *show*) echo "Environment=FLEET_SERVER_URL=https://secret.invalid FLEETD_MANAGED=1";; *) echo "stub systemctl $*";; esac'
stub journalctl 'echo "journal line"'

secret=hunter2-token-body
printf '%s' "$secret" >"$work/enrol/token"

mygroup=$(id -gn)

run() {
  PATH="$bin:$PATH" sh "$here/box-bootlog.sh" "$log" "$work/enrol" "$mygroup"
}

head -c 3000000 /dev/zero | tr '\0' 'x' >"$log"
echo OLD-TAIL >>"$log"
chmod 0600 "$log"
run

[ "$(ls -ln "$log" | cut -c1-10)" = "-rw-r-----" ] || { echo "log is not mode 0640" >&2; exit 1; }
[ "$(ls -l "$log" | awk '{print $4}')" = "$mygroup" ] || { echo "log group was not set" >&2; exit 1; }
rm -f "$log"
run
[ "$(ls -ln "$log" | cut -c1-10)" = "-rw-r-----" ] || { echo "a new log is not mode 0640" >&2; exit 1; }
head -c 3000000 /dev/zero | tr '\0' 'x' >"$log"
echo OLD-TAIL >>"$log"
run

[ "$(wc -c <"$log")" -lt 1100000 ] || { echo "previous log was not capped" >&2; exit 1; }
grep -q OLD-TAIL "$log" || { echo "capping dropped the newest previous line" >&2; exit 1; }
grep -q 'stub systemctl --failed' "$log" || { echo "failed units not dumped" >&2; exit 1; }
grep -q 'stub systemctl status fleetd' "$log" || { echo "fleetd status not dumped" >&2; exit 1; }
grep -q '^token 18 bytes$' "$log" || { echo "token file name and size missing" >&2; exit 1; }
grep -q '^FLEETD_MANAGED$' "$log" || { echo "environment names missing" >&2; exit 1; }
grep -q '^journal line$' "$log" || { echo "journal not appended" >&2; exit 1; }
if grep -q "$secret" "$log"; then
  echo "token contents were logged" >&2
  exit 1
fi
if grep -q 'secret.invalid' "$log"; then
  echo "an environment value was logged" >&2
  exit 1
fi

echo "box-bootlog: ok"
