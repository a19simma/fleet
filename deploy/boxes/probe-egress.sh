#!/usr/bin/env bash
set -uo pipefail

CONNECT_TIMEOUT="${PROBE_TIMEOUT:-5}"

usage() {
  cat >&2 <<'USAGE'
usage: probe-egress.sh [-h|--help|--dry-run]

Required environment (host or address, port where noted):
  PROBE_RFC1918_HOST    live RFC1918 address outside the node and pod ranges
  PROBE_RFC1918_PORT    open TCP port on it
  PROBE_NODE_HOST       sandbox node address
  PROBE_NODE_PORT       open TCP port on the node (for example kubelet)
  PROBE_API_HOST        Kubernetes API address
  PROBE_API_PORT        its port
  PROBE_SERVER_HOST     fleet-server host
  PROBE_SERVER_DENIED_PORT   port that must stay closed to boxes (7071)
  PROBE_SERVER_ALLOWED_PORT  port that must stay open to boxes (7073)
  PROBE_REGISTRY_HOST   container registry host
  PROBE_REGISTRY_PORT   registry port (default 443)
  PROBE_LOGIN_HOST      Anthropic login host
  PROBE_API_MODEL_HOST  Anthropic API host
Optional:
  PROBE_TIMEOUT         seconds per connection (default 5)
  PROBE_SKIP_GUEST_CHECK=1  skip the hypervisor flag check (never in a real run)

A refused probe passes only on a timeout. A fast reset means the address is
reachable and the policy is not dropping it. Each probe first runs a positive
control (the registry connect) so a dead network cannot pass as a refusal.
USAGE
}

case "${1:-}" in
  -h | --help) usage; exit 0 ;;
  --dry-run) DRY=1 ;;
  "") DRY=0 ;;
  *) usage; exit 64 ;;
esac

REQUIRED=(
  PROBE_RFC1918_HOST PROBE_RFC1918_PORT PROBE_NODE_HOST PROBE_NODE_PORT
  PROBE_API_HOST PROBE_API_PORT PROBE_SERVER_HOST PROBE_SERVER_DENIED_PORT
  PROBE_SERVER_ALLOWED_PORT PROBE_REGISTRY_HOST PROBE_LOGIN_HOST
  PROBE_API_MODEL_HOST
)
missing=()
for v in "${REQUIRED[@]}"; do
  [ -n "${!v:-}" ] || missing+=("$v")
done
if [ "${#missing[@]}" -gt 0 ]; then
  echo "usage: missing ${missing[*]}" >&2
  usage
  exit 64
fi
REGISTRY_PORT="${PROBE_REGISTRY_PORT:-443}"

if [ "$DRY" = 1 ]; then
  echo "dry run: environment complete, no connection made"
  exit 0
fi

fail_precondition() {
  echo "PRECONDITION ABSENT: $*" >&2
  exit 2
}

command -v timeout >/dev/null || fail_precondition "timeout(1) missing"
[[ "$CONNECT_TIMEOUT" =~ ^[0-9]+$ ]] && [ "$CONNECT_TIMEOUT" -gt 0 ] ||
  fail_precondition "PROBE_TIMEOUT must be a positive integer"

if [ "${PROBE_SKIP_GUEST_CHECK:-0}" != 1 ]; then
  grep -qw hypervisor /proc/cpuinfo 2>/dev/null ||
    fail_precondition "not inside a VM guest: pod is not on the sandbox node under kata-qemu"
fi

tcp_state() {
  local host=$1 port=$2 rc
  timeout "$CONNECT_TIMEOUT" bash -c 'exec 3<>"/dev/tcp/$1/$2"' _ "$host" "$port" 2>/dev/null
  rc=$?
  case $rc in
    0) echo open ;;
    124) echo timeout ;;
    *) echo reset ;;
  esac
}

mismatches=0

control() {
  local s
  s=$(tcp_state "$PROBE_REGISTRY_HOST" "$REGISTRY_PORT")
  [ "$s" = open ] ||
    fail_precondition "positive control failed: registry connect gave $s (policy over-blocks or network is down)"
}

expect_refused() {
  local name=$1 host=$2 port=$3 s
  control
  s=$(tcp_state "$host" "$port")
  if [ "$s" = timeout ]; then
    echo "PASS refused  $name"
  else
    echo "FAIL refused  $name: got $s, expected timeout"
    mismatches=$((mismatches + 1))
  fi
}

expect_allowed() {
  local name=$1 host=$2 port=$3 s
  s=$(tcp_state "$host" "$port")
  if [ "$s" = open ]; then
    echo "PASS allowed  $name"
  else
    echo "FAIL allowed  $name: got $s, expected open"
    mismatches=$((mismatches + 1))
  fi
}

expect_refused "rfc1918" "$PROBE_RFC1918_HOST" "$PROBE_RFC1918_PORT"
expect_refused "node-ip" "$PROBE_NODE_HOST" "$PROBE_NODE_PORT"
expect_refused "k8s-api" "$PROBE_API_HOST" "$PROBE_API_PORT"
expect_refused "server-port-closed" "$PROBE_SERVER_HOST" "$PROBE_SERVER_DENIED_PORT"
expect_allowed "server-port-open" "$PROBE_SERVER_HOST" "$PROBE_SERVER_ALLOWED_PORT"
expect_allowed "registry" "$PROBE_REGISTRY_HOST" "$REGISTRY_PORT"
expect_allowed "anthropic-login" "$PROBE_LOGIN_HOST" 443
expect_allowed "anthropic-api" "$PROBE_API_MODEL_HOST" 443

if [ "$mismatches" -gt 0 ]; then
  echo "$mismatches probe(s) mismatched" >&2
  exit 1
fi
echo "all probes matched"
