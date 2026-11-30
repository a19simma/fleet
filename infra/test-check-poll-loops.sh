#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
check="$here/check-poll-loops.py"
fixtures="$here/fixtures/poll-loops"

python3 "$check" "$fixtures/pass"

expect_report() {
  if out=$(python3 "$check" "$fixtures/$1"); then
    echo "check-poll-loops passed $1" >&2
    exit 1
  fi
  shift
  for want in "$@"; do
    case "$out" in
      *"$want"*) ;;
      *) echo "check-poll-loops did not report '$want': $out" >&2; exit 1 ;;
    esac
  done
}

if out=$(python3 "$check" "$fixtures/fail"); then
  echo "check-poll-loops passed a polling loop with no bound" >&2
  exit 1
fi
for name in poll.rs poll.sh; do
  case "$out" in
    *"$name"*) ;;
    *) echo "check-poll-loops did not report $name" >&2; exit 1 ;;
  esac
done

expect_report fail-oneline "poll.sh:2:"
expect_report fail-inline "poll.rs:2:" "poll.rs:11:" "poll.rs:17:"
expect_report fail-nested "poll.rs:2:"
expect_report fail-bound "poll.rs:2:" "poll.rs:10:" "poll.sh:2:"

if python3 "$check" "$fixtures/allowed" >/dev/null; then
  echo "check-poll-loops passed an unbounded loop without an allow file" >&2
  exit 1
fi
python3 "$check" --allow "$fixtures/allowed/poll.allow" "$fixtures/allowed"

if python3 "$check" --allow "$fixtures/stale/poll.allow" "$fixtures/stale" >/dev/null; then
  echo "check-poll-loops passed a stale allow entry" >&2
  exit 1
fi

for moved in moved changed; do
  if python3 "$check" --allow "$fixtures/$moved/poll.allow" "$fixtures/$moved" >/dev/null; then
    echo "check-poll-loops kept an allowance for a $moved loop" >&2
    exit 1
  fi
done

python3 "$check" --allow "$here/poll-loops.allow" "$here/.."
echo "check-poll-loops tests passed"
