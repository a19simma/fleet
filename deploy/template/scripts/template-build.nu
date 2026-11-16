const VM = "192.168.1.89"
const VM_USER = "agent"
const PVE = "192.168.1.2"
const VMID = 199
const SECRETS = "~/.config/agent-swarm"
const RELEASES_BASE_URL = "https://github.com"
const RELEASES_REPO = "simon/fleet-releases"
const FLEET_TAG = "v0.4.3"
const PUEUE_VERSION = "v4.0.4"
const SSH_OPTS = [-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes]

def ssh-vm [cmd: string] {
  ^ssh ...$SSH_OPTS $"($VM_USER)@($VM)" $cmd
  if $env.LAST_EXIT_CODE != 0 {
    error make {msg: $"ssh failed with exit code ($env.LAST_EXIT_CODE): ($cmd | lines | first)"}
  }
}

def ssh-vm-stdin [cmd: string] {
  let input = $in
  $input | ^ssh ...$SSH_OPTS $"($VM_USER)@($VM)" $cmd
  if $env.LAST_EXIT_CODE != 0 {
    error make {msg: $"ssh failed with exit code ($env.LAST_EXIT_CODE): ($cmd | lines | first)"}
  }
}

def read-secret [name: string] {
  let path = ($SECRETS | path expand | path join $name)
  if not ($path | path exists) { error make {msg: $"secret missing: ($path)"} }
  let mode = if $nu.os-info.name == "macos" { ^stat -f %Lp $path } else { ^stat -c %a $path } | str trim
  if $mode != "600" { error make {msg: $"secret ($path) has mode ($mode), expected 600"} }
  open --raw $path | str trim
}

def step [n: int, name: string] { print $"[($n)] ($name)" }

def box-file [name: string] { $env.FILE_PWD | path dirname | path join box $name }

def step1 [] {
  mut up = false
  for _ in 1..40 {
    ^ssh ...$SSH_OPTS -o ConnectTimeout=5 $"($VM_USER)@($VM)" true | ignore
    if $env.LAST_EXIT_CODE == 0 { $up = true; break }
    sleep 5sec
  }
  if not $up { error make {msg: $"ssh to ($VM) not up after 40 tries"} }
  ssh-vm "cloud-init status --wait; rc=$?; [ $rc -eq 0 ] || [ $rc -eq 2 ]"
}

def step2 [] {
  ssh-vm "sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get install -y git stow curl ca-certificates gnupg jq unzip docker.io
sudo usermod -aG docker agent"
}

def step3 [] {
  let assets = $"($RELEASES_BASE_URL)/($RELEASES_REPO)/releases/download/($FLEET_TAG)"
  ssh-vm $"set -eu
curl --proto '=https' --tlsv1.2 -fsSL ($assets)/install.sh -o /tmp/fleet-install.sh
sudo sh /tmp/fleet-install.sh --base-url ($RELEASES_BASE_URL) --repo ($RELEASES_REPO) --tag ($FLEET_TAG)
rm -f /tmp/fleet-install.sh
systemctl is-enabled fleetd
if systemctl is-active --quiet fleetd; then exit 1; fi"
}

def pueue-digests [] {
  if (which gh | is-empty) { error make {msg: "gh not found"} }
  let rows = (^gh api $"repos/Nukesor/pueue/releases/tags/($PUEUE_VERSION)" --jq '.assets[]|[.name,.digest]|@tsv' | lines | split column "\t" name digest)
  ["pueue" "pueued"] | each {|bin|
    let asset = $"($bin)-x86_64-unknown-linux-musl"
    let hit = ($rows | where name == $asset)
    if ($hit | is-empty) or ($hit.0.digest | is-empty) { error make {msg: $"no digest for ($asset)"} }
    {bin: $bin, asset: $asset, sha: ($hit.0.digest | str replace "sha256:" "")}
  }
}

def step4 [] {
  let unit_dir = "/home/agent/.config/systemd/user"
  for item in (pueue-digests) {
    let url = $"https://github.com/Nukesor/pueue/releases/download/($PUEUE_VERSION)/($item.asset)"
    ssh-vm $"set -eu
curl -fsSL ($url) -o /tmp/($item.asset)
echo '($item.sha)  /tmp/($item.asset)' | sha256sum -c -
sudo install -m 755 /tmp/($item.asset) /usr/local/bin/($item.bin)"
  }
  open --raw (box-file pueued.service) | ssh-vm-stdin $"mkdir -p ($unit_dir) && cat > ($unit_dir)/pueued.service"
  ssh-vm "sudo loginctl enable-linger agent"
  ssh-vm $"mkdir -p ($unit_dir)/default.target.wants && ln -sf ../pueued.service ($unit_dir)/default.target.wants/pueued.service"
}

def step5 [] {
  let ver = (^mise --version | split row " " | first | str trim | str replace -r '^v' '')
  let token = $"(read-secret github-token)\n"
  $token | ssh-vm-stdin $"sh -c 'read -r GITHUB_TOKEN; export GITHUB_TOKEN; curl -fsSL https://mise.run | MISE_VERSION=v($ver) sh'"
  open --raw (box-file mise.toml) | ssh-vm-stdin "mkdir -p /home/agent/.config/mise && cat > /home/agent/.config/mise/config.toml"
  $token | ssh-vm-stdin "sh -c 'read -r GITHUB_TOKEN; export GITHUB_TOKEN; $HOME/.local/bin/mise install'"
  ssh-vm "~/.local/bin/mise settings add trusted_config_paths /home/agent/repos"
  ssh-vm "~/.local/bin/mise which nu"
  ssh-vm "~/.local/bin/mise which claude"
  let claude = (open (box-file mise.toml) | get tools.claude)
  let install = ($env.FILE_PWD | path dirname | path dirname | path join box install.sh)
  open --raw $install | ssh-vm-stdin $"sudo sh -s -- --claude-only --claude-version ($claude)"
}

def step6 [] {
  open --raw (box-file bashrc) | ssh-vm-stdin "cat > /home/agent/.bashrc"
  open --raw (box-file workmux.yaml) | ssh-vm-stdin "mkdir -p /home/agent/.config/workmux && cat > /home/agent/.config/workmux/config.yaml"
  open --raw (box-file workmux-overlay.yaml) | ssh-vm-stdin "cat > /home/agent/.config/workmux/box-overlay.yaml"
  open --raw (box-file swarm-claude) | ssh-vm-stdin "cat > /tmp/swarm-claude && sudo install -m 755 /tmp/swarm-claude /usr/local/bin/swarm-claude"
  open --raw (box-file wma) | ssh-vm-stdin "mkdir -p /home/agent/.local/bin && cat > /home/agent/.local/bin/wma && chmod 755 /home/agent/.local/bin/wma"
  ssh-vm "set -eu
mkdir -p /home/agent/repos
if [ -d /home/agent/repos/configs ]; then git -C /home/agent/repos/configs pull --ff-only; else git clone https://github.com/a19simma/configs /home/agent/repos/configs; fi"
  open --raw (box-file swarm-stow.sh) | ssh-vm-stdin "cat > /home/agent/swarm-stow.sh"
  ssh-vm "sudo install -m 755 /home/agent/swarm-stow.sh /usr/local/bin/swarm-stow"
  ssh-vm "swarm-stow"
}

def gh-remote [args: string] {
  $"gh_run\() { if command -v gh >/dev/null 2>&1; then command gh \"$@\"; else \"$HOME/.local/bin/mise\" exec -- gh \"$@\"; fi; }; gh_run ($args)"
}

def step7 [] {
  let secrets_file = "/etc/swarm/secrets.env"
  ssh-vm "sudo mkdir -p /etc/swarm"
  open --raw (box-file swarm.env.template) | ssh-vm-stdin "sudo tee /etc/swarm/box.env >/dev/null && sudo chmod 644 /etc/swarm/box.env"
  ssh-vm "grep -qx 'DISABLE_UPDATES=1' /etc/swarm/box.env || echo 'DISABLE_UPDATES=1' | sudo tee -a /etc/swarm/box.env >/dev/null"
  ssh-vm $"sudo install -m 640 -o fleetd -g agent /dev/null ($secrets_file)"
  $"CLAUDE_CODE_OAUTH_TOKEN=(read-secret claude-token)\n" | ssh-vm-stdin $"sudo tee ($secrets_file) >/dev/null"
  open --raw (box-file claude.json) | ssh-vm-stdin "umask 077; cat > /home/agent/.claude.json; chmod 600 /home/agent/.claude.json"
  let token = (read-secret github-token)
  let login = (try { $"($token)\n" | ssh-vm-stdin (gh-remote "auth login --hostname github.com --git-protocol https --with-token --insecure-storage"); null } catch {|e| $e.msg })
  if $login == null {
    ssh-vm (gh-remote "auth setup-git")
    ssh-vm (gh-remote "auth status")
  } else {
    print $"gh login failed: ($login)"
    $"GH_TOKEN=($token)\n" | ssh-vm-stdin $"sudo tee -a ($secrets_file) >/dev/null"
    print "WARNING: gh login failed, fell back to GH_TOKEN in /etc/swarm/secrets.env; setup-git skipped"
  }
  ssh-vm "git config --global user.name >/dev/null || git config --global user.name agent-box"
  ssh-vm "git config --global user.email >/dev/null || git config --global user.email agent-box@localhost"
}

def step8 [] {
  open --raw (box-file swarm-firstboot.sh) | ssh-vm-stdin "cat > /tmp/swarm-firstboot.sh"
  open --raw (box-file swarm-firstboot.service) | ssh-vm-stdin "cat > /tmp/swarm-firstboot.service"
  ssh-vm "set -eu
sudo install -m 755 /tmp/swarm-firstboot.sh /usr/local/bin/swarm-firstboot
sudo install -m 644 /tmp/swarm-firstboot.service /etc/systemd/system/swarm-firstboot.service
sudo systemctl daemon-reload
sudo systemctl enable swarm-firstboot"
}

def step9 [] {
  "set -eu
cloud-init clean --logs --seed
truncate -s 0 /etc/machine-id
rm -f /var/lib/dbus/machine-id /etc/ssh/ssh_host_*
rm -f /home/agent/.bash_history /root/.bash_history /home/agent/.config/nushell/history.*
apt-get clean
fstrim -a || true
" | ssh-vm-stdin "sudo sh -s"
  try { ssh-vm "sudo poweroff" } catch { print "poweroff sent, ssh disconnected" }
}

def step10 [] {
  let target = $"root@($PVE)"
  let vmid = ($VMID | into string)
  mut stopped = false
  for _ in 1..30 {
    let out = (^ssh ...$SSH_OPTS $target qm status $vmid | complete)
    if ($out.stdout | str contains "status: stopped") { $stopped = true; break }
    sleep 5sec
  }
  if not $stopped { error make {msg: $"VM ($vmid) not stopped after 30 polls"} }
  ^ssh ...$SSH_OPTS $target qm template $vmid
  if $env.LAST_EXIT_CODE != 0 { error make {msg: $"qm template failed with exit code ($env.LAST_EXIT_CODE)"} }
  let cfg = (^ssh ...$SSH_OPTS $target qm config $vmid | lines)
  $cfg | where {|l| ($l | str starts-with "template") or ($l | str starts-with "name") } | each {|l| print $l } | ignore
}

def main [--from: int = 1] {
  let steps = [
    {n: 1, name: "wait for ssh and cloud-init", run: {|| step1 }}
    {n: 2, name: "apt packages", run: {|| step2 }}
    {n: 3, name: "fleetd", run: {|| step3 }}
    {n: 4, name: "pueue", run: {|| step4 }}
    {n: 5, name: "mise tools", run: {|| step5 }}
    {n: 6, name: "configs and stow", run: {|| step6 }}
    {n: 7, name: "secrets and gh auth", run: {|| step7 }}
    {n: 8, name: "firstboot unit", run: {|| step8 }}
    {n: 9, name: "cleanup and poweroff", run: {|| step9 }}
    {n: 10, name: "convert to template", run: {|| step10 }}
  ]
  for s in $steps {
    if $s.n >= $from {
      step $s.n $s.name
      try { do $s.run } catch {|e|
        print $"step ($s.n) failed: ($e.msg)"
        error make {msg: $"step ($s.n) failed: ($e.msg)"}
      }
    }
  }
}
