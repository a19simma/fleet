#!/bin/sh
set -eu
umask 077
src=/run/box-identity
install -d -m 0755 /etc/swarm
install -m 0600 -o fleetd -g fleetd "$src/secrets.env" /etc/swarm/secrets.env
{
  echo DISABLE_UPDATES=1
  cat "$src/box.env"
} >/etc/swarm/box.env
chmod 0644 /etc/swarm/box.env
