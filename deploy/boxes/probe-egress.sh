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
  PROBE_PEER_POD_HOST   live pod address of another box, reachable without the policy
  PROBE_PEER_POD_PORT   open TCP port on it
  PROBE_PEER_POD_LIVE   set to 1 after the README liveness pre-check passed for it
  PROBE_IPV6_HOST       live IPv6 address, reachable without the policy
  PROBE_IPV6_PORT       open TCP port on it
  PROBE_IPV6_LIVE       set to 1 after the README liveness pre-check passed for it
Optional:
  PROBE_TIMEOUT         seconds per connection (default 5)

Run it inside a box guest. The script cannot verify where it runs.

A refused probe passes only on a timeout. A fast refusal means the address is
reachable and the policy is not dropping it. A probe error (DNS failure, a bash
without /dev/tcp) is neither: it says nothing about the policy and fails the
probe. Each refused probe first runs a positive control (the registry connect)
so a dead network cannot pass as a refusal. The IPv6 probe adds a loopback
control that proves the tool parses IPv6 literals.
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
  PROBE_API_MODEL_HOST PROBE_PEER_POD_HOST PROBE_PEER_POD_PORT PROBE_PEER_POD_LIVE
  PROBE_IPV6_HOST PROBE_IPV6_PORT PROBE_IPV6_LIVE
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

for v in PROBE_PEER_POD_LIVE PROBE_IPV6_LIVE; do
  [ "${!v}" = 1 ] || fail_precondition "$v must be 1: run the README liveness pre-check first"
done

command -v bash >/dev/null || fail_precondition "bash missing"

tcp_state() {
  local host=$1 port=$2 rc err
  err=$(timeout "$CONNECT_TIMEOUT" bash -c 'exec 3<>"/dev/tcp/$1/$2"' _ "$host" "$port" 2>&1)
  rc=$?
  case $rc in
    0) echo open ;;
    124) echo timeout ;;
    *)
      case $err in
        *"Connection refused"* | *"No route to host"* | *"unreachable"*) echo refused ;;
        *) echo error ;;
      esac
      ;;
  esac
}

dev_tcp_state=$(tcp_state 127.0.0.1 1)
case $dev_tcp_state in
  refused | open) ;;
  *) fail_precondition "bash cannot open /dev/tcp sockets here (loopback gave $dev_tcp_state)" ;;
esac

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
  case $s in
    timeout) echo "PASS refused  $name" ;;
    refused)
      echo "FAIL refused  $name: got refused (reachable, the policy is not dropping it), expected timeout"
      mismatches=$((mismatches + 1))
      ;;
    open)
      echo "FAIL refused  $name: got open (reachable, the policy is not dropping it), expected timeout"
      mismatches=$((mismatches + 1))
      ;;
    *)
      echo "FAIL refused  $name: probe error (DNS failure or tool failure), no policy result"
      mismatches=$((mismatches + 1))
      ;;
  esac
}

ipv6_control() {
  local s
  s=$(tcp_state ::1 1)
  [ "$s" = refused ] || [ "$s" = open ] ||
    fail_precondition "IPv6 control failed: loopback ::1 gave $s (no IPv6 or no literal support)"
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
expect_refused "peer-pod" "$PROBE_PEER_POD_HOST" "$PROBE_PEER_POD_PORT"
expect_allowed "server-port-open" "$PROBE_SERVER_HOST" "$PROBE_SERVER_ALLOWED_PORT"
expect_allowed "registry" "$PROBE_REGISTRY_HOST" "$REGISTRY_PORT"
expect_allowed "anthropic-login" "$PROBE_LOGIN_HOST" 443
expect_allowed "anthropic-api" "$PROBE_API_MODEL_HOST" 443

ipv6_control
expect_refused "ipv6" "$PROBE_IPV6_HOST" "$PROBE_IPV6_PORT"

if [ "$mismatches" -gt 0 ]; then
  echo "$mismatches probe(s) mismatched" >&2
  exit 1
fi
echo "all probes matched"
