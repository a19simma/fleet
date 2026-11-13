#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
base=${SCRATCH:-${TMPDIR:-/tmp}}
mkdir -p "$base"
scratch=$(mktemp -d "$base/fleet-install-test.XXXXXX")
failures=0

stubs="$scratch/stubs"
fixture="$scratch/fixture"
mkdir -p "$stubs" "$fixture/pkg/deploy/sysusers.d" "$fixture/pkg/deploy/tmpfiles.d" "$fixture/pkg/deploy/polkit" "$fixture/pkg/bin"

for f in sysusers.d/fleet.conf tmpfiles.d/fleet.conf polkit/50-fleet-agent.rules fleet-agent@.service fleet-env@.service fleet-tool-install@.service fleetd-systemd.service managed-settings.json; do
  echo x >"$fixture/pkg/deploy/$f"
done
echo x >"$fixture/pkg/bin/fleetd"
(cd "$fixture/pkg/bin" && tar -czf "$fixture/fleetd-x86_64-unknown-linux-musl.tar.gz" fleetd)
(cd "$fixture/pkg/deploy" && tar -czf "$fixture/fleet-deploy.tar.gz" .)
: >"$fixture/SHA256SUMS"

cat >"$stubs/id" <<'SH'
#!/bin/sh
echo 0
SH
cat >"$stubs/uname" <<'SH'
#!/bin/sh
echo x86_64
SH
cat >"$stubs/curl" <<'SH'
#!/bin/sh
out=""
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
cp "$FIXTURE/${url##*/}" "$out"
SH
cat >"$stubs/install" <<'SH'
#!/bin/sh
args=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o|-g) shift 2 ;;
    *) args="$args $1"; shift ;;
  esac
done
exec /usr/bin/install $args
SH
cat >"$stubs/chown" <<'SH'
#!/bin/sh
echo "chown $*" >>"$CALLS"
SH
cat >"$stubs/chmod" <<'SH'
#!/bin/sh
echo "chmod $*" >>"$CALLS"
exec /bin/chmod "$@"
SH
cat >"$stubs/sha256sum" <<'SH'
#!/bin/sh
cat >/dev/null
SH
for tool in systemctl systemd-sysusers systemd-tmpfiles pkaction; do
  printf '#!/bin/sh\nexit 0\n' >"$stubs/$tool"
done
chmod +x "$stubs"/*

run_install() {
  FIXTURE="$fixture" CALLS="$2" PATH="$stubs:$PATH" sh "$here/install.sh" --base-url https://forge.example --repo owner/repo --tag v1.2.3 --root "$1" >"$1.log" 2>&1
}

root="$scratch/with-secrets"
calls="$scratch/with-secrets.calls"
: >"$calls"
mkdir -p "$root/etc/swarm"
echo CLAUDE_CODE_OAUTH_TOKEN=x >"$root/etc/swarm/secrets.env"
/bin/chmod 0640 "$root/etc/swarm/secrets.env"
if ! run_install "$root" "$calls"; then
  echo "FAIL: install did not complete: $(cat "$root.log")" >&2
  failures=$((failures + 1))
elif grep -q 'secrets.env' "$calls"; then
  echo "FAIL: install touched secrets.env: $(grep 'secrets.env' "$calls")" >&2
  failures=$((failures + 1))
else
  echo "ok: install leaves an existing secrets.env alone"
fi

root="$scratch/fresh"
calls="$scratch/fresh.calls"
: >"$calls"
if run_install "$root" "$calls" && [ -x "$root/usr/local/bin/fleetd" ] && [ -f "$root/etc/fleetd/config.toml" ] && [ -d "$root/etc/swarm" ]; then
  echo "ok: install lays out fleetd, config and /etc/swarm under --root"
else
  echo "FAIL: install under a fresh root did not lay out fleetd" >&2
  failures=$((failures + 1))
fi

if sh "$here/install.sh" --base-url https://forge.example --repo owner/repo --tag v1.2.3 --root relative >/dev/null 2>&1; then
  echo "FAIL: relative --root was accepted" >&2
  failures=$((failures + 1))
else
  echo "ok: relative --root rejected"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "all checks passed"
