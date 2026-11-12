#!/bin/sh
set -eu
umask 077

root=""
systemctl_cmd="systemctl"
owner=""
mode=""
name=""
url=""

die() {
  echo "box-enroll: $1" >&2
  exit 2
}

while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || die "missing value for $1"
  case "$1" in
    --root) root="$2" ;;
    --systemctl) systemctl_cmd="$2" ;;
    --owner) owner="$2" ;;
    --mode) mode="$2" ;;
    --name) name="$2" ;;
    --server-url) url="$2" ;;
    *) die "unknown argument: $1" ;;
  esac
  shift 2
done

case "$name" in
  "" | *[!a-z0-9-]*) die "--name must be lowercase letters, digits and hyphens" ;;
esac
case "$url" in
  "" | *[!A-Za-z0-9.:/_-]*) die "--server-url has a character outside the allowlist" ;;
esac
case "$url" in
  http://* | https://*) ;;
  *) die "--server-url must start with http:// or https://" ;;
esac

IFS= read -r tok || [ -n "$tok" ] || die "no token on stdin"
if IFS= read -r _extra; then
  die "token must be a single line"
fi
[ "${#tok}" -le 512 ] || die "token is longer than 512 characters"
case "$tok" in
  "" | *[!A-Za-z0-9._~+/=-]*) die "token is empty or has a character outside the allowlist" ;;
esac

etc="$root/etc/swarm"
secrets="$etc/secrets.env"
boxenv="$etc/box.env"
mkdir -p "$etc"

if [ -z "$owner" ] || [ -z "$mode" ]; then
  if [ -f "$secrets" ]; then
    owner="${owner:-$(stat -c '%U:%G' "$secrets")}"
    mode="${mode:-$(stat -c '%a' "$secrets")}"
  elif grep -q '^User=fleetd$' "$root/etc/systemd/system/fleetd.service" 2>/dev/null; then
    owner="${owner:-fleetd:fleetd}"
    mode="${mode:-0600}"
  else
    owner="${owner:-root:agent}"
    mode="${mode:-0640}"
  fi
fi

current() {
  sed -n "s/^$2=//p" "$1" 2>/dev/null | tail -n 1
}

upsert() {
  file="$1"
  key="$2"
  value="$3"
  file_owner="$4"
  file_mode="$5"
  tmp="$file.tmp.$$"
  if [ -f "$file" ]; then
    grep -v "^$key=" "$file" >"$tmp" || true
  else
    : >"$tmp"
  fi
  printf '%s=%s\n' "$key" "$value" >>"$tmp"
  if [ -n "$file_owner" ]; then
    chown "$file_owner" "$tmp"
  fi
  chmod "$file_mode" "$tmp"
  mv "$tmp" "$file"
}

changed=0
if [ "$(current "$secrets" FLEET_TOKEN)" != "$tok" ]; then
  upsert "$secrets" FLEET_TOKEN "$tok" "$owner" "$mode"
  changed=1
fi
if [ "$(current "$boxenv" FLEET_BOX_NAME)" != "$name" ]; then
  upsert "$boxenv" FLEET_BOX_NAME "$name" "" 0644
  changed=1
fi
if [ "$(current "$boxenv" FLEET_SERVER_URL)" != "$url" ]; then
  upsert "$boxenv" FLEET_SERVER_URL "$url" "" 0644
  changed=1
fi

if [ "$changed" -eq 1 ] || ! $systemctl_cmd is-active --quiet fleetd; then
  $systemctl_cmd restart fleetd
  echo "changed"
else
  echo "unchanged"
fi
