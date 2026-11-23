#!/bin/sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
work=$(mktemp -d)
digest=$(printf 'c%.0s' $(seq 1 64))

cargo_files="Dockerfile.fleet-server Dockerfile.release deploy/sandbox/Dockerfile.fleetd"
ui_files="Dockerfile.fleet-ui"

check_pin() {
  file=$1
  arg=$2
  if [ "$(grep -c "^ARG $arg=" "$root/$file")" -ne 1 ]; then
    echo "$file needs exactly one ARG $arg line" >&2
    exit 1
  fi
  if ! grep -Eqx "ARG $arg=[a-z0-9._/:-]+@sha256:[0-9a-f]{64}" "$root/$file"; then
    echo "$file: ARG $arg is not digest-pinned" >&2
    exit 1
  fi
  if ! grep -Eq "^FROM --platform=\\\$BUILDPLATFORM \\\$\\{$arg\\} AS " "$root/$file"; then
    echo "$file: no stage starts from \${$arg}" >&2
    exit 1
  fi
}

for f in $cargo_files; do check_pin "$f" BUILDER_IMAGE; done
for f in $ui_files; do check_pin "$f" UI_BUILDER_IMAGE; done

for f in $cargo_files $ui_files; do
  mkdir -p "$work/tree/$(dirname "$f")"
  cp "$root/$f" "$work/tree/$f"
done

sh "$here/pin-builder.sh" cargo "harbor.example.com/fleet/fleet-builder@sha256:$digest" "$work/tree"
for f in $cargo_files; do
  grep -qx "ARG BUILDER_IMAGE=harbor.example.com/fleet/fleet-builder@sha256:$digest" "$work/tree/$f"
  diff "$root/$f" "$work/tree/$f" | grep -c '^>' | grep -qx 1
done
for f in $ui_files; do
  cmp -s "$root/$f" "$work/tree/$f"
done

sh "$here/pin-builder.sh" ui "harbor.example.com/fleet/fleet-ui-builder@sha256:$digest" "$work/tree"
for f in $ui_files; do
  grep -qx "ARG UI_BUILDER_IMAGE=harbor.example.com/fleet/fleet-ui-builder@sha256:$digest" "$work/tree/$f"
done

before=$(cat "$work/tree/Dockerfile.fleet-server")
for bad in "harbor.example.com/fleet/fleet-builder:1.0.0" "repo@sha256:abc" "repo@sha256:$digest extra"; do
  if sh "$here/pin-builder.sh" cargo "$bad" "$work/tree" 2>/dev/null; then
    echo "pin-builder accepted $bad" >&2
    exit 1
  fi
done
[ "$before" = "$(cat "$work/tree/Dockerfile.fleet-server")" ]
if sh "$here/pin-builder.sh" other "repo@sha256:$digest" "$work/tree" 2>/dev/null; then
  echo "pin-builder accepted an unknown kind" >&2
  exit 1
fi

mkdir -p "$work/hash/deploy/builder" "$work/hash/deploy/ui-builder" "$work/hash/ui"
cp "$here/Dockerfile" "$here/skeleton.sh" "$work/hash/deploy/builder/"
cat >"$work/hash/Cargo.lock" <<'LOCK'
version = 4

[[package]]
name = "fleet-core"
version = "0.6.10"

[[package]]
name = "serde"
version = "1.0.229"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"
LOCK
base=$(sh "$here/deps-hash.sh" "$work/hash")
sed 's/^version = "0.6.10"/version = "0.6.11"/' "$work/hash/Cargo.lock" >"$work/hash/Cargo.lock.new" && mv "$work/hash/Cargo.lock.new" "$work/hash/Cargo.lock"
[ "$base" = "$(sh "$here/deps-hash.sh" "$work/hash")" ]
sed 's/^version = "1.0.229"/version = "1.0.230"/' "$work/hash/Cargo.lock" >"$work/hash/Cargo.lock.new" && mv "$work/hash/Cargo.lock.new" "$work/hash/Cargo.lock"
[ "$base" != "$(sh "$here/deps-hash.sh" "$work/hash")" ]

cp "$root/deploy/ui-builder/Dockerfile" "$work/hash/deploy/ui-builder/"
cp "$root/ui/package.json" "$root/ui/package-lock.json" "$root/ui/.npmrc" "$work/hash/ui/"
ui_base=$(sh "$root/deploy/ui-builder/deps-hash.sh" "$work/hash")
printf '\n' >>"$work/hash/ui/package-lock.json"
[ "$ui_base" != "$(sh "$root/deploy/ui-builder/deps-hash.sh" "$work/hash")" ]

echo "builder pins: ok"
