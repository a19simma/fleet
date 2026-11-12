#!/bin/sh
set -eu

STATE=/var/lib/tailscale/tailscaled.state
KEYFILE=/etc/swarm/tailscale-key
AGENT_HOME=/home/agent

if [ -e "$STATE" ]; then
  exit 0
fi

systemctl enable --now tailscaled

KEY=$(cat "$KEYFILE")
if ! tailscale up --auth-key="$KEY" --advertise-tags=tag:agent-box --hostname="$(hostname)" --ssh; then
  systemctl disable --now tailscaled || true
  rm -f "$STATE"
  echo "swarm-firstboot: tailscale up failed" >&2
  exit 1
fi
unset KEY

as_agent() {
  runuser -u agent -- env HOME="$AGENT_HOME" XDG_RUNTIME_DIR="/run/user/$(id -u agent)" "$@"
}

best_effort() {
  "$@" || echo "swarm-firstboot: best effort step failed: $*" >&2
}

pueue_parallel() {
  for _ in 1 2 3 4 5 6; do
    if as_agent /usr/local/bin/pueue parallel 1 >/dev/null 2>&1; then
      return 0
    fi
    sleep 2
  done
  return 1
}

best_effort as_agent git -C "$AGENT_HOME/repos/configs" pull --ff-only
best_effort as_agent /usr/local/bin/swarm-stow
best_effort pueue_parallel

exit 0
