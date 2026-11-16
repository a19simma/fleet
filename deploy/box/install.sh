#!/bin/sh
set -eu

usage() {
  echo "usage: install.sh --base-url <https://forge host> --repo <owner/repo> --tag <vX.Y.Z> --claude-version <X.Y.Z> [--update-host <name>] [--root <dir>]" >&2
  echo "       install.sh --claude-only --claude-version <X.Y.Z> [--update-host <name>] [--root <dir>]" >&2
  exit 2
}

base_url=""
repo=""
tag=""
root=""
claude_version=""
update_host=""
claude_only=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --base-url) [ "$#" -ge 2 ] || usage; base_url="$2"; shift 2 ;;
    --repo) [ "$#" -ge 2 ] || usage; repo="$2"; shift 2 ;;
    --tag) [ "$#" -ge 2 ] || usage; tag="$2"; shift 2 ;;
    --root) [ "$#" -ge 2 ] || usage; root="$2"; shift 2 ;;
    --claude-version) [ "$#" -ge 2 ] || usage; claude_version="$2"; shift 2 ;;
    --update-host) [ "$#" -ge 2 ] || usage; update_host="$2"; [ -n "$update_host" ] || usage; shift 2 ;;
    --claude-only) claude_only=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$claude_version" ] || usage
case "$root" in ""|/*) ;; *) usage ;; esac
if [ "$claude_only" -eq 1 ]; then
  [ -z "$base_url" ] && [ -z "$repo" ] && [ -z "$tag" ] || usage
else
  [ -n "$base_url" ] && [ -n "$repo" ] && [ -n "$tag" ] || usage
fi

if [ "$claude_only" -eq 0 ]; then
case "$base_url" in https://*) ;; *) echo "install: --base-url must be https://" >&2; exit 2 ;; esac
case "$base_url" in *[!A-Za-z0-9.:/_-]*) echo "install: bad --base-url" >&2; exit 2 ;; esac
case "$repo" in */*) ;; *) echo "install: --repo must be owner/repo" >&2; exit 2 ;; esac
case "$repo" in *[!A-Za-z0-9._/-]*) echo "install: bad --repo" >&2; exit 2 ;; esac
case "$tag" in v[0-9]*.[0-9]*.[0-9]*) ;; *) echo "install: --tag must look like v1.2.3" >&2; exit 2 ;; esac
case "$tag" in *[!A-Za-z0-9._+-]*) echo "install: bad --tag" >&2; exit 2 ;; esac
fi
case "$claude_version" in [0-9]*.[0-9]*.[0-9]*) ;; *) echo "install: --claude-version must look like 1.2.3" >&2; exit 2 ;; esac
case "$claude_version" in *[!0-9.]*) echo "install: bad --claude-version" >&2; exit 2 ;; esac
if [ -n "$update_host" ]; then
  bad_host() { echo "install: --update-host must be a lowercase DNS host name" >&2; exit 2; }
  case "$update_host" in *[!a-z0-9.-]*|.*|*.|*..*|-*|*-|*.-*|*-.*) bad_host ;; esac
  case "${update_host##*.}" in *[!a-z]*) bad_host ;; esac
  [ "${#update_host}" -le 253 ] || bad_host
  printf '%s\n' "$update_host" | awk -F. '{ for (i = 1; i <= NF; i++) if (length($i) > 63) exit 1 }' || bad_host
fi

[ "$(id -u)" -eq 0 ] || { echo "install: run as root" >&2; exit 1; }

case "$(uname -m)" in
  x86_64) target=x86_64-unknown-linux-musl; claude_arch=x64 ;;
  aarch64) target=aarch64-unknown-linux-musl; claude_arch=arm64 ;;
  *) echo "install: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
if [ -f /lib/libc.musl-x86_64.so.1 ] || [ -f /lib/libc.musl-aarch64.so.1 ] || ldd /bin/ls 2>&1 | grep -q musl; then
  claude_platform="linux-$claude_arch-musl"
else
  claude_platform="linux-$claude_arch"
fi

tools="curl sha256sum systemd-run"
[ "$claude_only" -eq 1 ] || tools="$tools tar systemctl systemd-sysusers systemd-tmpfiles"
for tool in $tools; do
  command -v "$tool" >/dev/null 2>&1 || { echo "install: missing $tool" >&2; exit 1; }
done

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

if [ "$claude_only" -eq 0 ]; then
assets="$base_url/$repo/releases/download/$tag"
fetch() {
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$work/$1" "$assets/$1"
}

fleetd_tar="fleetd-$target.tar.gz"
fetch SHA256SUMS
fetch "$fleetd_tar"
fetch fleet-deploy.tar.gz
(cd "$work" && grep -E " (\*)?($fleetd_tar|fleet-deploy.tar.gz)\$" SHA256SUMS | sha256sum -c -)
fi

claude_assets="https://downloads.claude.ai/claude-code-releases/$claude_version"
curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$work/claude-manifest.json" "$claude_assets/manifest.json"
curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$work/claude" "$claude_assets/$claude_platform/claude"
claude_sum="$(tr -d ' \t\r\n' <"$work/claude-manifest.json" | sed -n "s/.*\"$claude_platform\":{[^}]*\"checksum\":\"\([0-9a-f]\{64\}\)\".*/\1/p")"
[ -n "$claude_sum" ] || { echo "install: no claude checksum for $claude_platform" >&2; exit 1; }
[ "$(sha256sum "$work/claude" | cut -d ' ' -f 1)" = "$claude_sum" ] || { echo "install: claude checksum mismatch" >&2; exit 1; }

if [ "$claude_only" -eq 0 ]; then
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
fi
install -d -m 0755 "$root/etc/swarm" "$root/etc/fleetd" "$root/usr/local/bin"

install -d -m 0755 -o root -g root "$root/opt/claude" "$root/opt/claude/$claude_version"
install -m 0755 -o root -g root "$work/claude" "$root/opt/claude/$claude_version/claude"
printf '%s\n' "$claude_version" > "$work/VERSION"
install -m 0644 -o root -g root "$work/VERSION" "$root/opt/claude/VERSION"
ln -sfn "/opt/claude/$claude_version/claude" "$root/usr/local/bin/claude-real"

claude_bin_line='claude_bin = "/usr/local/bin/claude-real"'
passthrough_line='agent_env_passthrough = ["DISABLE_UPDATES"]'
hosts_line=""
[ -z "$update_host" ] || hosts_line="update_hosts = [\"$update_host\"]"
config="$root/etc/fleetd/config.toml"
if [ -e "$config" ]; then
  awk -v line="$claude_bin_line" -v pass="$passthrough_line" -v hosts="$hosts_line" '
    function top() { print line; print pass; if (hosts != "") print hosts; done = 1 }
    !done && /^[[:space:]]*\[/ { top() }
    !done && /^[[:space:]]*claude_bin[[:space:]]*=/ { next }
    !done && hosts != "" && /^[[:space:]]*update_hosts[[:space:]]*=/ {
      if ($0 !~ /\][[:space:]]*(#.*)?$/) { bad = 2; exit 2 }
      next
    }
    !done && /^[[:space:]]*agent_env_passthrough[[:space:]]*=/ {
      if ($0 !~ /\][[:space:]]*(#.*)?$/) { bad = 1; exit 1 }
      if ($0 !~ /"DISABLE_UPDATES"/) {
        if ($0 ~ /\[[[:space:]]*\]/) sub(/\[[[:space:]]*\]/, "[\"DISABLE_UPDATES\"]")
        else sub(/[[:space:]]*\][[:space:]]*(#.*)?$/, ", \"DISABLE_UPDATES\"]")
      }
      pass = $0
      next
    }
    { print }
    END { if (!bad && !done) top() }
  ' "$config" > "$work/config.toml" || {
    if [ "$?" -eq 2 ]; then
      echo "install: update_hosts in config.toml must be a one-line list" >&2
    else
      echo "install: agent_env_passthrough in config.toml must be a one-line list" >&2
    fi
    exit 1
  }
else
  printf 'agent_launcher = "systemd"\njob_group = "fleet-work"\n%s\n%s\n' "$claude_bin_line" "$passthrough_line" > "$work/config.toml"
  [ -z "$hosts_line" ] || printf '%s\n' "$hosts_line" >> "$work/config.toml"
fi
install -m 0644 -o root -g root "$work/config.toml" "$config"

box_env="$root/etc/swarm/box.env"
if [ -e "$box_env" ]; then
  grep -v '^DISABLE_UPDATES=' "$box_env" > "$work/box.env" || true
else
  : > "$work/box.env"
fi
echo 'DISABLE_UPDATES=1' >> "$work/box.env"
install -m 0644 -o root -g root "$work/box.env" "$box_env"

if [ "$claude_only" -eq 0 ]; then
  systemctl daemon-reload
  systemctl enable fleetd.service >/dev/null
fi

if ! systemd-run --wait --pipe --quiet --collect \
  -p User=fleet-job -p Group=fleet-work -p UMask=0007 \
  -p NoNewPrivileges=yes -p ProtectSystem=strict -p ProtectHome=yes \
  -p ProtectProc=invisible -p ProcSubset=pid -p PrivateNetwork=yes -p PrivateTmp=yes \
  -p RestrictSUIDSGID=yes -p LockPersonality=yes -p CapabilityBoundingSet= \
  -p InaccessiblePaths=/etc/swarm -p Environment=DISABLE_UPDATES=1 \
  /usr/local/bin/claude-real --version >/dev/null; then
  echo "install: fleet-job cannot run /usr/local/bin/claude-real --version under the fleet-agent sandbox" >&2
  exit 1
fi

if [ "$claude_only" -eq 1 ]; then
  echo "installed claude $claude_version ($claude_platform)"
  exit 0
fi
echo "installed fleetd $tag ($target) and claude $claude_version ($claude_platform); not started: enroll the box to write its token and start it"
