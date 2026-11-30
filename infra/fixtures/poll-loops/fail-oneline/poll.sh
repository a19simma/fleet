#!/bin/sh
while ! curl -fsS "$URL" >/dev/null 2>&1; do sleep 1; done
