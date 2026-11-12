#!/bin/sh
set -eu

usage() {
  echo "usage: install.sh --base-url <https://forge host> --repo <owner/repo> --tag <vX.Y.Z> [--root <dir>]" >&2
  exit 2
}

base_url=""
repo=""
tag=""
root=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --base-url) [ "$#" -ge 2 ] || usage; base_url="$2"; shift 2 ;;
    --repo) [ "$#" -ge 2 ] || usage; repo="$2"; shift 2 ;;
    --tag) [ "$#" -ge 2 ] || usage; tag="$2"; shift 2 ;;
    --root) [ "$#" -ge 2 ] || usage; root="$2"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$base_url" ] && [ -n "$repo" ] && [ -n "$tag" ] || usage
case "$root" in ""|/*) ;; *) usage ;; esac

case "$base_url" in https://*) ;; *) echo "install: --base-url must be https://" >&2; exit 2 ;; esac
case "$base_url" in *[!A-Za-z0-9.:/_-]*) echo "install: bad --base-url" >&2; exit 2 ;; esac
case "$repo" in */*) ;; *) echo "install: --repo must be owner/repo" >&2; exit 2 ;; esac
case "$repo" in *[!A-Za-z0-9._/-]*) echo "install: bad --repo" >&2; exit 2 ;; esac
case "$tag" in v[0-9]*.[0-9]*.[0-9]*) ;; *) echo "install: --tag must look like v1.2.3" >&2; exit 2 ;; esac
case "$tag" in *[!A-Za-z0-9._+-]*) echo "install: bad --tag" >&2; exit 2 ;; esac

[ "$(id -u)" -eq 0 ] || { echo "install: run as root" >&2; exit 1; }

case "$(uname -m)" in
  x86_64) target=x86_64-unknown-linux-musl ;;
  aarch64) target=aarch64-unknown-linux-musl ;;
  *) echo "install: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

for tool in curl tar sha256sum systemctl systemd-sysusers systemd-tmpfiles; do
  command -v "$tool" >/dev/null 2>&1 || { echo "install: missing $tool" >&2; exit 1; }
done

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

assets="$base_url/$repo/releases/download/$tag"
fetch() {
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$work/$1" "$assets/$1"
}

fleetd_tar="fleetd-$target.tar.gz"
fetch SHA256SUMS
fetch "$fleetd_tar"
fetch fleet-deploy.tar.gz
(cd "$work" && grep -E " (\*)?($fleetd_tar|fleet-deploy.tar.gz)\$" SHA256SUMS | sha256sum -c -)

mkdir "$work/bin" "$work/deploy"
tar -xzf "$work/$fleetd_tar" -C "$work/bin" fleetd
tar -xzf "$work/fleet-deploy.tar.gz" -C "$work/deploy"

install -d -m 0755 "$root/usr/local/bin"
install -m 0755 -o root -g root "$work/bin/fleetd" "$root/usr/local/bin/fleetd"

if ! command -v pkaction >/dev/null 2>&1; then
  DEBIAN_FRONTEND=noninteractive apt-get install -y polkitd >/dev/null
fi
install -d -m 0755 "$root/etc/sysusers.d" "$root/etc/tmpfiles.d" "$root/etc/polkit-1/rules.d" "$root/etc/systemd/system"

d="$work/deploy"
install -m 0644 "$d/sysusers.d/fleet.conf" "$root/etc/sysusers.d/fleet.conf"
install -m 0644 "$d/tmpfiles.d/fleet.conf" "$root/etc/tmpfiles.d/fleet.conf"
install -m 0644 "$d/polkit/50-fleet-agent.rules" "$root/etc/polkit-1/rules.d/50-fleet-agent.rules"
install -m 0644 "$d/fleet-agent@.service" "$root/etc/systemd/system/fleet-agent@.service"
install -m 0644 "$d/fleet-env@.service" "$root/etc/systemd/system/fleet-env@.service"
install -m 0644 "$d/fleet-tool-install@.service" "$root/etc/systemd/system/fleet-tool-install@.service"
install -m 0644 "$d/fleetd-systemd.service" "$root/etc/systemd/system/fleetd.service"
install -d -m 0755 "$root/etc/claude-code"
install -m 0644 -o root -g root "$d/managed-settings.json" "$root/etc/claude-code/managed-settings.json"

systemd-sysusers
systemd-tmpfiles --create
install -d -m 0755 "$root/etc/swarm" "$root/etc/fleetd"

if [ ! -e "$root/etc/fleetd/config.toml" ]; then
  printf 'agent_launcher = "systemd"\njob_group = "fleet-work"\n' > "$root/etc/fleetd/config.toml"
  chmod 0644 "$root/etc/fleetd/config.toml"
fi

systemctl daemon-reload
systemctl enable fleetd.service >/dev/null

echo "installed fleetd $tag ($target); not started: enroll the box to write its token and start it"
