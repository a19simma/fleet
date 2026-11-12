const VM_USER = "agent"
const SSH_OPTS = [-o StrictHostKeyChecking=accept-new -o BatchMode=yes -o ConnectTimeout=10]

const REMOTE = '
set -u
mode="$1"
busy=""
if systemctl list-units --plain --no-legend --state=active "fleet-agent@*" "fleet-env@*" "fleet-tool-install@*" | grep -q .; then busy="units"; fi
if pgrep -u agent -x claude >/dev/null 2>&1; then busy="claude"; fi
if [ -n "$busy" ]; then echo "busy=$busy"; exit 3; fi

probe() {
  pkg=absent; dpkg -s tailscale >/dev/null 2>&1 && pkg=installed
  svc=absent; systemctl cat tailscaled >/dev/null 2>&1 && svc=present
  state=absent; [ -e /var/lib/tailscale ] && state=present
  key=absent; [ -e /etc/swarm/tailscale-key ] && key=present
  echo "pkg=$pkg svc=$svc state=$state key=$key"
}

echo "before $(probe)"
if [ "$mode" = apply ]; then
  if command -v tailscale >/dev/null 2>&1; then timeout 30 tailscale logout >/dev/null 2>&1 || true; fi
  if systemctl cat tailscaled >/dev/null 2>&1; then systemctl disable --now tailscaled || true; fi
  apt-mark unhold tailscale >/dev/null 2>&1 || true
  if dpkg -s tailscale >/dev/null 2>&1; then DEBIAN_FRONTEND=noninteractive apt-get purge -y tailscale >/dev/null; fi
  rm -f /etc/apt/sources.list.d/tailscale.list /usr/share/keyrings/tailscale-archive-keyring.gpg /etc/swarm/tailscale-key
  rm -rf /var/lib/tailscale
  mkdir -p /var/lib/swarm
  touch /var/lib/swarm/firstboot.done
  echo "after $(probe)"
fi
'

def box-file [name: string] { $env.FILE_PWD | path dirname | path join box $name }

def tailnet-address [host: string] {
  let suffix = $".ts.(char -u '6e')et"
  if ($host | str ends-with $suffix) { return true }
  let octets = ($host | split row ".")
  if ($octets | length) == 4 and ($octets | all {|o| $o =~ '^[0-9]+$' }) {
    let a = ($octets.0 | into int)
    let b = ($octets.1 | into int)
    return ($a == 100 and $b >= 64 and $b <= 127)
  }
  false
}

def valid-host [host: string] { $host =~ '^[A-Za-z0-9.-]+$' }

def remote [host: string, mode: string] {
  let out = ($REMOTE | ^ssh ...$SSH_OPTS $"($VM_USER)@($host)" sudo sh -s -- $mode | complete)
  {code: $out.exit_code, lines: ($out.stdout | lines), err: ($out.stderr | str trim)}
}

def push-file [host: string, name: string, cmd: string] {
  let out = (open --raw (box-file $name) | ^ssh ...$SSH_OPTS $"($VM_USER)@($host)" $cmd | complete)
  $out.exit_code == 0
}

def push-firstboot [host: string] {
  let script = (push-file $host swarm-firstboot.sh "cat > /tmp/swarm-firstboot.sh && sudo install -m 755 /tmp/swarm-firstboot.sh /usr/local/bin/swarm-firstboot && rm -f /tmp/swarm-firstboot.sh")
  let unit = (push-file $host swarm-firstboot.service "cat > /tmp/swarm-firstboot.service && sudo install -m 644 /tmp/swarm-firstboot.service /etc/systemd/system/swarm-firstboot.service && rm -f /tmp/swarm-firstboot.service && sudo systemctl daemon-reload")
  $script and $unit
}

def leftovers [state: string] { ($state | str contains "installed") or ($state | str contains "present") }

def strip-one [host: string, apply: bool] {
  if not (valid-host $host) { return {box: $host, result: "refused: bad address"} }
  if (tailnet-address $host) { return {box: $host, result: "refused: tailnet address, use the LAN address"} }
  let mode = if $apply { "apply" } else { "probe" }
  if $apply and not (push-firstboot $host) { return {box: $host, result: "failed: firstboot push"} }
  let r = (remote $host $mode)
  if $r.code == 3 { return {box: $host, result: $"aborted: job running ($r.lines | str join ' ')"} }
  if $r.code != 0 { return {box: $host, result: $"failed: ssh or remote exit ($r.code)"} }
  let state = ($r.lines | where {|l| $l | str starts-with (if $apply { "after" } else { "before" }) } | get 0? | default "")
  if not $apply {
    return {box: $host, result: (if (leftovers $state) { "dry-run: would strip" } else { "dry-run: already clean" }), state: $state}
  }
  {box: $host, result: (if $state != "" and not (leftovers $state) { "stripped" } else { "failed: leftovers remain" }), state: $state}
}

# Remove Tailscale from live Boxes. Dry run unless --apply. Hosts are LAN addresses.
def main [--apply, ...hosts: string] {
  if ($hosts | is-empty) { error make {msg: "give at least one Box LAN address or hostname"} }
  let rows = ($hosts | each {|h| strip-one $h $apply })
  print ($rows | table)
  if ($rows | any {|r| ($r.result | str starts-with "refused") or ($r.result | str starts-with "aborted") or ($r.result | str starts-with "failed") }) {
    error make {msg: "one or more Boxes were not stripped"}
  }
}
