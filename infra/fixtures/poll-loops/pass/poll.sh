#!/bin/sh
deadline=$(( $(date +%s) + 90 ))
until curl -fsS "$URL" >/dev/null 2>&1; do
  if [ "$(date +%s)" -ge "$deadline" ]; then
    exit 1
  fi
  sleep 1
done

tries=0
while [ "$tries" -lt 30 ]; do tries=$((tries + 1)); sleep 1; done
for i in 1 2 3; do sleep 1; done
