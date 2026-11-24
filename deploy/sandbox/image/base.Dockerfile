FROM ubuntu:24.04

ARG APT_MIRROR=se.archive.ubuntu.com

ENV DEBIAN_FRONTEND=noninteractive

RUN sed -i "s|archive.ubuntu.com|${APT_MIRROR}|g" /etc/apt/sources.list.d/ubuntu.sources \
 && echo 'Acquire::Retries "5";' >/etc/apt/apt.conf.d/80-build-retries \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus polkitd iptables kmod procps xz-utils ca-certificates curl iproute2 git jq gcc libc6-dev pkg-config mold \
 && sed -i "s|${APT_MIRROR}|archive.ubuntu.com|g" /etc/apt/sources.list.d/ubuntu.sources \
 && rm -rf /var/lib/apt/lists/* /etc/apt/apt.conf.d/80-build-retries
