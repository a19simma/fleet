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
echo fake-claude >"$fixture/claude"
sum=0000000000000000000000000000000000000000000000000000000000000abc
printf '{"version":"2.1.289","platforms":{\n  "linux-x64": {"binary":"claude","checksum":"%s","size":1},\n  "linux-x64-musl": {"binary":"claude","checksum":"%s","size":1}\n}}\n' "$sum" "$sum" >"$fixture/manifest.json"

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
if [ "$1" = "-c" ]; then
  cat >/dev/null
else
  printf '%s  %s\n' "${CLAUDE_SUM:-0000000000000000000000000000000000000000000000000000000000000abc}" "$1"
fi
SH
cat >"$stubs/systemd-run" <<'SH'
#!/bin/sh
echo "systemd-run $*" >>"$CALLS"
exit "${SANDBOX_EXIT:-0}"
SH
cat >"$stubs/systemctl" <<'SH'
#!/bin/sh
echo "systemctl $*" >>"$CALLS"
SH
for tool in systemd-sysusers systemd-tmpfiles pkaction; do
  printf '#!/bin/sh\nexit 0\n' >"$stubs/$tool"
done
chmod +x "$stubs"/*

run_install() {
  run_root=$1
  run_calls=$2
  shift 2
  FIXTURE="$fixture" CALLS="$run_calls" PATH="$stubs:$PATH" sh "$here/install.sh" --base-url https://forge.example --repo owner/repo --tag v1.2.3 --claude-version 2.1.289 --root "$run_root" "$@" >"$run_root.log" 2>&1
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

root="$scratch/claude"
calls="$scratch/claude.calls"
: >"$calls"
mkdir -p "$root/etc/fleetd" "$root/etc/swarm"
printf 'agent_launcher = "systemd"\nclaude_bin = "claude"\nhook_socket = "/run/fleet/hook/fleetd.sock"\n\n[mise]\nclaude_bin = "kept"\n' >"$root/etc/fleetd/config.toml"
printf 'FLEETD_PORT=7071\nDISABLE_UPDATES=0\n' >"$root/etc/swarm/box.env"
if run_install "$root" "$calls" && run_install "$root" "$calls"; then
  cfg="$root/etc/fleetd/config.toml"
  if [ "$(cat "$root/opt/claude/2.1.289/claude")" = fake-claude ] && [ -x "$root/opt/claude/2.1.289/claude" ] \
    && [ "$(cat "$root/opt/claude/VERSION")" = 2.1.289 ] \
    && [ "$(readlink "$root/usr/local/bin/claude-real")" = /opt/claude/2.1.289/claude ]; then
    echo "ok: install puts claude under /opt/claude/<version> with VERSION and the claude-real link"
  else
    echo "FAIL: claude layout wrong: $(ls -lR "$root/opt" 2>&1)" >&2
    failures=$((failures + 1))
  fi
  want='agent_launcher = "systemd"
hook_socket = "/run/fleet/hook/fleetd.sock"

claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]
[mise]
claude_bin = "kept"'
  if [ "$(cat "$cfg")" = "$want" ]; then
    echo "ok: install replaces only the top-level claude_bin and keeps other keys, twice"
  else
    echo "FAIL: config.toml after two installs: $(cat "$cfg")" >&2
    failures=$((failures + 1))
  fi
  if [ "$(cat "$root/etc/swarm/box.env")" = "FLEETD_PORT=7071
DISABLE_UPDATES=1" ]; then
    echo "ok: install sets DISABLE_UPDATES=1 once in box.env"
  else
    echo "FAIL: box.env: $(cat "$root/etc/swarm/box.env")" >&2
    failures=$((failures + 1))
  fi
  if grep -q 'systemd-run .*User=fleet-job.*ProtectHome=yes.* /usr/local/bin/claude-real --version' "$calls"; then
    echo "ok: install checks claude-real as fleet-job under the sandbox"
  else
    echo "FAIL: no sandbox check call: $(cat "$calls")" >&2
    failures=$((failures + 1))
  fi
else
  echo "FAIL: install with an existing config did not complete: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

root="$scratch/fresh-config"
calls="$scratch/fresh-config.calls"
: >"$calls"
if run_install "$root" "$calls" && grep -qx 'claude_bin = "/usr/local/bin/claude-real"' "$root/etc/fleetd/config.toml" && grep -qx 'agent_launcher = "systemd"' "$root/etc/fleetd/config.toml" && [ "$(cat "$root/etc/swarm/box.env")" = DISABLE_UPDATES=1 ]; then
  echo "ok: a fresh config carries claude_bin and a fresh box.env DISABLE_UPDATES=1"
else
  echo "FAIL: fresh config: $(cat "$root/etc/fleetd/config.toml" "$root.log")" >&2
  failures=$((failures + 1))
fi

passthrough_case() {
  name=$1
  input=$2
  want=$3
  root="$scratch/passthrough-$name"
  mkdir -p "$root/etc/fleetd"
  if [ -n "$input" ]; then
    printf '%s\n' "$input" >"$root/etc/fleetd/config.toml"
  fi
  : >"$scratch/passthrough-$name.calls"
  if run_install "$root" "$scratch/passthrough-$name.calls" && run_install "$root" "$scratch/passthrough-$name.calls" \
    && [ "$(cat "$root/etc/fleetd/config.toml")" = "$want" ]; then
    echo "ok: agent_env_passthrough carries DISABLE_UPDATES once ($name)"
  else
    echo "FAIL: agent_env_passthrough ($name): $(cat "$root/etc/fleetd/config.toml" "$root.log")" >&2
    failures=$((failures + 1))
  fi
}

passthrough_case no-key 'agent_launcher = "systemd"' 'agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]'

passthrough_case other-names 'agent_env_passthrough = ["ANTHROPIC_BASE_URL", "FOO"]' 'claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["ANTHROPIC_BASE_URL", "FOO", "DISABLE_UPDATES"]'

passthrough_case already-present 'agent_env_passthrough = ["FOO", "DISABLE_UPDATES"]' 'claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["FOO", "DISABLE_UPDATES"]'

passthrough_case table-header 'agent_launcher = "systemd"
[mise]
agent_env_passthrough = ["kept"]' 'agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]
[mise]
agent_env_passthrough = ["kept"]'

update_host_case() {
  name=$1
  input=$2
  want=$3
  shift 3
  root="$scratch/update-host-$name"
  mkdir -p "$root/etc/fleetd"
  if [ -n "$input" ]; then
    printf '%s\n' "$input" >"$root/etc/fleetd/config.toml"
  fi
  : >"$scratch/update-host-$name.calls"
  if run_install "$root" "$scratch/update-host-$name.calls" "$@" && run_install "$root" "$scratch/update-host-$name.calls" "$@" \
    && [ "$(cat "$root/etc/fleetd/config.toml")" = "$want" ]; then
    echo "ok: update_hosts after two runs ($name)"
  else
    echo "FAIL: update_hosts ($name): $(cat "$root/etc/fleetd/config.toml" "$root.log")" >&2
    failures=$((failures + 1))
  fi
}

update_host_case absent 'agent_launcher = "systemd"' 'agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]'

update_host_case absent-keeps-existing 'update_hosts = ["old.example"]' 'update_hosts = ["old.example"]
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]'

update_host_case ignored-fresh '' 'agent_launcher = "systemd"
job_group = "fleet-work"
ask_enabled = true
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]' --update-host forge.example

update_host_case ignored-above-table 'agent_launcher = "systemd"
[mise]
update_hosts = ["kept"]' 'agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]
[mise]
update_hosts = ["kept"]' --update-host forge.example

update_host_case ignored-keeps-existing 'update_hosts = ["old.example", "github.com"]
agent_launcher = "systemd"' 'update_hosts = ["old.example", "github.com"]
agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]' --update-host forge.example

for any_host in Forge.example forge.example. forge.example:443 user@forge.example 192.0.2.1 'forge example' forge..example -forge.example; do
  root="$scratch/update-host-any"
  mkdir -p "$root/etc/fleetd"
  printf 'agent_launcher = "systemd"\n' >"$root/etc/fleetd/config.toml"
  if run_install "$root" "$scratch/update-host-any.calls" --update-host "$any_host" \
    && ! grep -q 'update_hosts' "$root/etc/fleetd/config.toml"; then
    echo "ok: --update-host $any_host is accepted and ignored"
  else
    echo "FAIL: --update-host $any_host gave the wrong outcome: $(cat "$root/etc/fleetd/config.toml" "$root.log")" >&2
    failures=$((failures + 1))
  fi
done

root="$scratch/update-hosts-multiline"
mkdir -p "$root/etc/fleetd"
printf 'update_hosts = [\n  "old.example",\n]\n' >"$root/etc/fleetd/config.toml"
if run_install "$root" "$scratch/update-hosts-multiline.calls" --update-host forge.example \
  && [ "$(cat "$root/etc/fleetd/config.toml")" = 'update_hosts = [
  "old.example",
]
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]' ]; then
  echo "ok: a multi-line update_hosts is kept as written"
else
  echo "FAIL: multi-line update_hosts gave the wrong outcome: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

root="$scratch/passthrough-multiline"
mkdir -p "$root/etc/fleetd"
printf 'agent_env_passthrough = [\n  "FOO",\n]\n' >"$root/etc/fleetd/config.toml"
if run_install "$root" "$scratch/passthrough-multiline.calls"; then
  echo "FAIL: install accepted a multi-line agent_env_passthrough" >&2
  failures=$((failures + 1))
elif grep -q 'agent_env_passthrough in config.toml must be a one-line list' "$root.log" && grep -q '"FOO",' "$root/etc/fleetd/config.toml"; then
  echo "ok: a multi-line agent_env_passthrough is refused and the config left alone"
else
  echo "FAIL: multi-line agent_env_passthrough gave the wrong outcome: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

passthrough_case fresh '' 'agent_launcher = "systemd"
job_group = "fleet-work"
ask_enabled = true
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["DISABLE_UPDATES"]'

run_claude_only() {
  FIXTURE="$fixture" CALLS="$2" PATH="$stubs:$PATH" sh "$here/install.sh" --claude-only --claude-version 2.1.289 --root "$1" >"$1.log" 2>&1
}

root="$scratch/claude-only"
calls="$scratch/claude-only.calls"
: >"$calls"
mkdir -p "$root/etc/fleetd"
printf 'agent_launcher = "systemd"\nagent_env_passthrough = ["FOO"]\n[mise]\nx = 1\n' >"$root/etc/fleetd/config.toml"
if run_claude_only "$root" "$calls" && run_claude_only "$root" "$calls"; then
  want='agent_launcher = "systemd"
claude_bin = "/usr/local/bin/claude-real"
agent_env_passthrough = ["FOO", "DISABLE_UPDATES"]
[mise]
x = 1'
  if [ "$(cat "$root/etc/fleetd/config.toml")" = "$want" ] \
    && [ "$(readlink "$root/usr/local/bin/claude-real")" = /opt/claude/2.1.289/claude ] \
    && [ "$(cat "$root/etc/swarm/box.env")" = DISABLE_UPDATES=1 ] \
    && [ ! -e "$root/usr/local/bin/fleetd" ] \
    && grep -q 'systemd-run .*User=fleet-job.*ProtectHome=yes.* /usr/local/bin/claude-real --version' "$calls"; then
    echo "ok: --claude-only installs claude, merges config, runs the sandbox check and skips fleetd"
  else
    echo "FAIL: --claude-only outcome: $(cat "$root/etc/fleetd/config.toml" "$calls" "$root.log")" >&2
    failures=$((failures + 1))
  fi
else
  echo "FAIL: --claude-only did not complete: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

root="$scratch/claude-only-refused"
: >"$scratch/claude-only-refused.calls"
if SANDBOX_EXIT=1 run_claude_only "$root" "$scratch/claude-only-refused.calls"; then
  echo "FAIL: --claude-only passed although the sandbox check failed" >&2
  failures=$((failures + 1))
elif grep -q 'fleet-job cannot run /usr/local/bin/claude-real' "$root.log"; then
  echo "ok: --claude-only exits non-zero when the sandbox check fails"
else
  echo "FAIL: --claude-only sandbox failure gave the wrong error: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

if FIXTURE="$fixture" CALLS="$scratch/claude-only-tag.calls" PATH="$stubs:$PATH" sh "$here/install.sh" --claude-only --tag v1.2.3 --claude-version 2.1.289 --root "$scratch/claude-only-tag" >"$scratch/claude-only-tag.log" 2>&1; then
  echo "FAIL: --claude-only accepted --tag" >&2
  failures=$((failures + 1))
elif grep -q 'usage:' "$scratch/claude-only-tag.log"; then
  echo "ok: --claude-only refuses release arguments"
else
  echo "FAIL: --claude-only with --tag gave the wrong error: $(cat "$scratch/claude-only-tag.log")" >&2
  failures=$((failures + 1))
fi

root="$scratch/sandbox-refused"
: >"$scratch/sandbox.calls"
if SANDBOX_EXIT=1 run_install "$root" "$scratch/sandbox.calls"; then
  echo "FAIL: install passed although the sandbox check failed" >&2
  failures=$((failures + 1))
elif grep -q 'fleet-job cannot run /usr/local/bin/claude-real' "$root.log"; then
  echo "ok: install exits non-zero when the sandbox check fails"
else
  echo "FAIL: sandbox failure gave the wrong error: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

root="$scratch/bad-sum"
: >"$scratch/bad-sum.calls"
if CLAUDE_SUM=1111111111111111111111111111111111111111111111111111111111111111 run_install "$root" "$scratch/bad-sum.calls"; then
  echo "FAIL: install accepted a claude binary with the wrong checksum" >&2
  failures=$((failures + 1))
elif grep -q 'claude checksum mismatch' "$root.log" && [ ! -e "$root/opt/claude" ]; then
  echo "ok: a claude checksum mismatch stops the install before /opt/claude"
else
  echo "FAIL: bad checksum gave the wrong outcome: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

if FIXTURE="$fixture" CALLS="$scratch/noversion.calls" PATH="$stubs:$PATH" sh "$here/install.sh" --base-url https://forge.example --repo owner/repo --tag v1.2.3 --root "$scratch/noversion" >"$scratch/noversion.log" 2>&1; then
  echo "FAIL: install ran without --claude-version" >&2
  failures=$((failures + 1))
elif grep -q 'usage:' "$scratch/noversion.log"; then
  echo "ok: missing --claude-version is refused"
else
  echo "FAIL: missing --claude-version gave the wrong error: $(cat "$scratch/noversion.log")" >&2
  failures=$((failures + 1))
fi

if sh "$here/install.sh" --base-url https://forge.example --repo owner/repo --tag v1.2.3 --claude-version 2.1.289 --root relative >/dev/null 2>&1; then
  echo "FAIL: relative --root was accepted" >&2
  failures=$((failures + 1))
else
  echo "ok: relative --root rejected"
fi

own_args="--enrol abc_DEF-123 --server-url https://fleet.example"
root="$scratch/own"
calls="$scratch/own.calls"
: >"$calls"
mkdir -p "$root/etc/swarm"
printf 'FLEETD_PORT=7071\nFLEETD_OWN_BOX=0\n' >"$root/etc/swarm/box.env"
if run_install "$root" "$calls" $own_args && run_install "$root" "$calls" $own_args; then
  code="$root/var/lib/fleetd/enrol-code"
  mode=$(stat -c %a "$code" 2>/dev/null || stat -f %Lp "$code")
  if [ "$(cat "$code")" = abc_DEF-123 ] && [ "$mode" = 600 ] \
    && [ "$(grep -c '^FLEETD_OWN_BOX=1$' "$root/etc/swarm/box.env")" = 1 ] \
    && [ "$(grep -c '^FLEETD_OWN_BOX=0$' "$root/etc/swarm/box.env")" = 0 ] \
    && grep -qx 'FLEET_SERVER_URL=https://fleet.example' "$root/etc/swarm/box.env" \
    && grep -qx 'FLEETD_LOGINS_DIR=/home/user/.claude-logins' "$root/etc/swarm/box.env" \
    && grep -qx 'FLEETD_PORT=7071' "$root/etc/swarm/box.env" \
    && grep -q '^u fleet-owner ' "$root/etc/sysusers.d/fleet-own.conf" \
    && grep -q '^d /home/user/.claude-logins/main 3770 fleet-owner fleet-login' "$root/etc/tmpfiles.d/fleet-own.conf" \
    && grep -qx 'systemctl restart fleetd.service' "$calls" \
    && grep -q 'claude-real auth login' "$root.log" \
    && grep -q 'fleet box logins' "$root.log"; then
    echo "ok: --enrol writes the 0600 code, the own-box env once, the login user and starts fleetd"
  else
    echo "FAIL: own-box install outcome: $(cat "$root/etc/swarm/box.env" "$calls" "$root.log")" >&2
    failures=$((failures + 1))
  fi
else
  echo "FAIL: own-box install did not complete: $(cat "$root.log")" >&2
  failures=$((failures + 1))
fi

expect_refused() {
  label=$1
  want=$2
  shift 2
  r="$scratch/refuse-$label"
  mkdir -p "$r/etc/swarm"
  if [ "$label" = with-token ]; then
    echo FLEET_TOKEN=x >"$r/etc/swarm/secrets.env"
  fi
  if run_install "$r" "$scratch/refuse-$label.calls" "$@"; then
    echo "FAIL: $label was accepted" >&2
    failures=$((failures + 1))
  elif grep -q -e "$want" "$r.log" && [ ! -e "$r/var/lib/fleetd/enrol-code" ]; then
    echo "ok: own-box install refuses $label"
  else
    echo "FAIL: $label gave the wrong refusal: $(cat "$r.log")" >&2
    failures=$((failures + 1))
  fi
}

: >"$scratch/refuse-bad-code.calls"
: >"$scratch/refuse-bad-url.calls"
: >"$scratch/refuse-no-url.calls"
: >"$scratch/refuse-with-token.calls"
expect_refused bad-code 'bad --enrol code' --enrol 'bad code;x' --server-url https://fleet.example
expect_refused bad-url 'must be https' --enrol abc123 --server-url http://fleet.example
expect_refused no-url usage --enrol abc123
expect_refused with-token FLEET_TOKEN --enrol abc123 --server-url https://fleet.example

deploy_dir=$(cd "$here/.." && pwd)
shipped_line() {
  file=$1
  line=$2
  if grep -qx -e "$line" "$deploy_dir/$file"; then
    echo "ok: $file carries $line"
  else
    echo "FAIL: $file lacks the line $line" >&2
    failures=$((failures + 1))
  fi
}

shipped_line fleetd-systemd.service 'ProtectHome=tmpfs'
shipped_line fleetd-systemd.service 'SupplementaryGroups=fleet-work systemd-journal'
shipped_line fleetd-systemd.service 'BindReadOnlyPaths=-/home/user/.claude-logins'
shipped_line fleet-agent@.service 'ProtectHome=tmpfs'
shipped_line fleet-agent@.service 'SupplementaryGroups=fleet-login'
shipped_line fleet-agent@.service 'BindPaths=-/home/user/.claude-logins'
shipped_line fleet-agent@.service 'ReadWritePaths=-/home/user/.claude-logins'
shipped_line sysusers.d/fleet.conf 'g fleet-login -'
shipped_line sysusers.d/fleet.conf 'm fleet-job fleet-login'
shipped_line tmpfiles.d/fleet.conf 'd /home/user/.claude-logins 2775 root fleet-login -'

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "all checks passed"
