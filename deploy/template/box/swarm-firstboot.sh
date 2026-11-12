#!/bin/sh
set -eu

MARKER=/var/lib/swarm/firstboot.done
AGENT_HOME=/home/agent

if [ -e "$MARKER" ]; then
  exit 0
fi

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

mkdir -p "$(dirname "$MARKER")"
touch "$MARKER"

exit 0
