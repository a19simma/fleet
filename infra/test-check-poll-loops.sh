#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
check="$here/check-poll-loops.py"
fixtures="$here/fixtures/poll-loops"

python3 "$check" "$fixtures/pass"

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

if python3 "$check" "$fixtures/allowed" >/dev/null; then
  echo "check-poll-loops passed an unbounded loop without an allow file" >&2
  exit 1
fi
python3 "$check" --allow "$fixtures/allowed/poll.allow" "$fixtures/allowed"

if python3 "$check" --allow "$fixtures/stale/poll.allow" "$fixtures/stale" >/dev/null; then
  echo "check-poll-loops passed a stale allow entry" >&2
  exit 1
fi

python3 "$check" --allow "$here/poll-loops.allow" "$here/.."
echo "check-poll-loops tests passed"
