#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
check="$here/check-doc-links.py"
fixtures="$here/fixtures/doc-links"

python3 "$check" "$fixtures/pass"

expect_fail() {
  if out=$(python3 "$check" "$fixtures/$1"); then
    echo "check-doc-links passed $1" >&2
    exit 1
  fi
  case "$out" in
    *"$2"*) ;;
    *) echo "check-doc-links did not report '$2' for $1: $out" >&2; exit 1 ;;
  esac
}

expect_fail fail-list "page.md is linked twice"
expect_fail fail-loose "page.md is linked twice"
expect_fail fail-nested "list.md:4: page.md is linked twice"
expect_fail fail-encoding "bad.md: file is not valid UTF-8"
expect_fail fail-number "ADR 0011 is already listed"
expect_fail fail-file "ADR 0011 is used by"

python3 "$check" "$here/.."
echo "check-doc-links tests passed"
