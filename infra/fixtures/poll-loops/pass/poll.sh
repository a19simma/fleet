#!/bin/sh
deadline=$(( $(date +%s) + 90 ))
until curl -fsS "$URL" >/dev/null 2>&1; do
  if [ "$(date +%s)" -ge "$deadline" ]; then
    exit 1
  fi
  sleep 1
done
