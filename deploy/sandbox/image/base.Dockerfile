FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

RUN echo 'Acquire::Retries "5";' >/etc/apt/apt.conf.d/80-build-retries \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus polkitd iptables kmod procps xz-utils ca-certificates curl iproute2 git \
 && rm -rf /var/lib/apt/lists/* /etc/apt/apt.conf.d/80-build-retries
