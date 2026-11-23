#!/bin/sh
set -eu

src=${1:?usage: skeleton.sh <workspace dir> <out dir>}
out=${2:?usage: skeleton.sh <workspace dir> <out dir>}

mkdir -p "$out/crates"
cp "$src/Cargo.toml" "$src/Cargo.lock" "$out/"

for manifest in "$src"/crates/*/Cargo.toml; do
  dir=$(dirname "$manifest")
  name=$(basename "$dir")
  dest=$out/crates/$name
  mkdir -p "$dest/src"
  cp "$manifest" "$dest/Cargo.toml"
  for target in lib.rs main.rs; do
    if [ -f "$dir/src/$target" ]; then
      : >"$dest/src/$target"
    fi
  done
  if [ -d "$dir/src/bin" ]; then
    mkdir -p "$dest/src/bin"
    for bin in "$dir"/src/bin/*.rs; do
      : >"$dest/src/bin/$(basename "$bin")"
    done
  fi
  if [ -f "$dir/build.rs" ]; then
    echo 'fn main() {}' >"$dest/build.rs"
  fi
done
