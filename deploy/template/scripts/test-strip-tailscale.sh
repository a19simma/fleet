#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
base=${SCRATCH:-${TMPDIR:-/tmp}}
mkdir -p "$base"
scratch=$(mktemp -d "$base/fleet-strip-test.XXXXXX")
failures=0
cgn=$(printf "%s" 10)0

mkdir -p "$scratch/stubs"
cat >"$scratch/stubs/ssh" <<'SH'
#!/bin/sh
cat >/dev/null
case "$*" in
  *"-- probe"*) printf '%s\n' "$STUB_PROBE"; exit "${STUB_CODE:-0}" ;;
  *"-- apply"*) printf '%s\n' "$STUB_PROBE"; exit "${STUB_CODE:-0}" ;;
  *swarm-firstboot*) exit "${STUB_PUSH:-0}" ;;
  *) exit 0 ;;
esac
SH
chmod +x "$scratch/stubs/ssh"

run() {
  STUB_PROBE="$1" STUB_CODE="$2" PATH="$scratch/stubs:$PATH" nu "$here/strip-tailscale.nu" "$3" 2>&1 || true
}

run_apply() {
  STUB_PROBE="$1" STUB_CODE="$2" STUB_PUSH="${4:-0}" PATH="$scratch/stubs:$PATH" nu "$here/strip-tailscale.nu" --apply "$3" 2>&1 || true
}

expect() {
  if printf '%s\n' "$2" | grep -q "$3"; then
    echo "ok: $1"
  else
    echo "FAIL: $1: $2" >&2
    failures=$((failures + 1))
  fi
}

expect "tailnet octet refused" "$(run "" 0 "$cgn.100.1.1")" "refused: tailnet address"
expect "tailnet suffix refused" "$(run "" 0 "box.example.$(printf 'ts.%s' net)")" "refused: tailnet address"
expect "tailnet range start refused" "$(run "" 0 "$cgn.64.0.1")" "refused: tailnet address"
expect "tailnet range end refused" "$(run "" 0 "$cgn.127.255.1")" "refused: tailnet address"
expect "address below the range allowed" "$(run 'before pkg=absent svc=absent state=absent key=absent' 0 "$cgn.63.0.1")" "dry-run: already clean"
expect "address above the range allowed" "$(run 'before pkg=absent svc=absent state=absent key=absent' 0 "$cgn.128.0.1")" "dry-run: already clean"
expect "bad address refused" "$(run "" 0 'a;b')" "refused: bad address"
expect "dirty box reported in dry run" "$(run 'before pkg=installed svc=present state=present key=present' 0 192.168.1.50)" "dry-run: would strip"
expect "package-only box reported in dry run" "$(run 'before pkg=installed svc=absent state=absent key=absent' 0 192.168.1.50)" "dry-run: would strip"
expect "service-only leftover reported in dry run" "$(run 'before pkg=absent svc=present state=absent key=absent' 0 192.168.1.50)" "dry-run: would strip"
expect "state-only leftover reported in dry run" "$(run 'before pkg=absent svc=absent state=present key=absent' 0 192.168.1.50)" "dry-run: would strip"
expect "key-only leftover reported in dry run" "$(run 'before pkg=absent svc=absent state=absent key=present' 0 192.168.1.50)" "dry-run: would strip"
expect "clean box reported in dry run" "$(run 'before pkg=absent svc=absent state=absent key=absent' 0 192.168.1.50)" "dry-run: already clean"
expect "busy box aborted" "$(run 'busy=units' 3 192.168.1.50)" "aborted: job running"
 
clean_after='before pkg=installed svc=present state=present key=present
after pkg=absent svc=absent state=absent key=absent'
dirty_after='before pkg=installed svc=present state=present key=present
after pkg=installed svc=absent state=absent key=absent'
expect "apply reports stripped" "$(run_apply "$clean_after" 0 192.168.1.50)" "stripped"
expect "apply with leftovers fails" "$(run_apply "$dirty_after" 0 192.168.1.50)" "failed: leftovers remain"
expect "apply without an after line fails" "$(run_apply 'before pkg=absent svc=absent state=absent key=absent' 0 192.168.1.50)" "failed: leftovers remain"
expect "apply aborts when the firstboot push fails" "$(run_apply "$clean_after" 0 192.168.1.50 1)" "failed: firstboot push"
expect "apply aborts on a busy box" "$(run_apply 'busy=claude' 3 192.168.1.50)" "aborted: job running"

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "all checks passed"
