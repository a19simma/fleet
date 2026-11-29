#!/bin/sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
image=fleet-builder:verify
pg=fleet-verify-pg-$(date +%s)-$$
password=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
suffix=$(uname -m)

sh "$root/infra/test-check-poll-loops.sh"
sh "$root/infra/test-check-doc-links.sh"

docker build -f "$root/deploy/builder/Dockerfile" -t "$image" "$root"

docker run -d --name "$pg" -e POSTGRES_PASSWORD="$password" postgres:17 >/dev/null
trap 'docker rm -fv "$pg" >/dev/null 2>&1 || true' EXIT INT TERM

deadline=$(( $(date +%s) + 90 ))
until docker exec "$pg" psql -U postgres -h 127.0.0.1 -c 'select 1' >/dev/null 2>&1; do
  if [ "$(date +%s)" -ge "$deadline" ]; then
    echo "verify: postgres did not accept connections in 90 s" >&2
    exit 1
  fi
  sleep 1
done

docker run --rm --user 1000:1000 \
  --network "container:$pg" \
  -v "$root:/src" \
  -v "fleet-verify-target-$suffix:/cache/target" \
  -v "fleet-verify-registry-$suffix:/usr/local/cargo/registry" \
  -e CARGO_TARGET_DIR=/cache/target \
  -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_INCREMENTAL=0 \
  -e DATABASE_URL="postgres://postgres:$password@127.0.0.1:5432/postgres" \
  -w /src \
  "$image" \
  sh -c 'cargo fmt --check \
    && cargo clippy --workspace --all-targets -- -D warnings \
    && cargo nextest run --workspace --no-fail-fast \
    && cargo test --workspace --doc'
