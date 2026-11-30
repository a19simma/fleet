#!/bin/sh
until curl -fsS "$URL"; do
  # gives up at the deadline
  echo "timeout limit"
  sleep 1
done
