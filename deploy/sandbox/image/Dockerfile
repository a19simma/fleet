FROM ubuntu:24.04

ARG DOCKER_VERSION=29.9.3
ARG DOCKER_SHA256=3fb5d1f13014c18cc54945bc177c58a9056a482dada031e17d12cf2e6922c973
ARG CLAUDE_VERSION=2.1.289

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus polkitd iptables kmod procps xz-utils ca-certificates curl iproute2 git \
 && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL -o /tmp/docker.tgz "https://download.docker.com/linux/static/stable/x86_64/docker-${DOCKER_VERSION}.tgz" \
 && echo "${DOCKER_SHA256}  /tmp/docker.tgz" | sha256sum -c - \
 && tar -xzf /tmp/docker.tgz --strip-components=1 -C /usr/local/bin \
 && rm /tmp/docker.tgz

RUN base="https://downloads.claude.ai/claude-code-releases/${CLAUDE_VERSION}" \
 && curl -fsSL -o /tmp/manifest.json "$base/manifest.json" \
 && curl -fsSL -o /tmp/claude "$base/linux-x64/claude" \
 && sum="$(tr -d ' \t\r\n' </tmp/manifest.json | sed -n 's/.*"linux-x64":{[^}]*"checksum":"\([0-9a-f]\{64\}\)".*/\1/p')" \
 && [ -n "$sum" ] && echo "$sum  /tmp/claude" | sha256sum -c - \
 && install -d /opt/claude/${CLAUDE_VERSION} \
 && install -m 0755 /tmp/claude /opt/claude/${CLAUDE_VERSION}/claude \
 && echo "${CLAUDE_VERSION}" >/opt/claude/VERSION \
 && ln -sfn /opt/claude/${CLAUDE_VERSION}/claude /usr/local/bin/claude-real \
 && ln -sfn /opt/claude/${CLAUDE_VERSION}/claude /usr/local/bin/claude \
 && rm /tmp/manifest.json /tmp/claude

COPY fleetd /usr/local/bin/fleetd
COPY deploy/ /tmp/deploy/

RUN chmod 0755 /usr/local/bin/fleetd \
 && d=/tmp/deploy \
 && install -d /etc/sysusers.d /etc/tmpfiles.d /etc/polkit-1/rules.d /etc/systemd/system /etc/claude-code /etc/swarm /etc/fleetd \
 && install -m 0644 $d/sysusers.d/fleet.conf /etc/sysusers.d/fleet.conf \
 && install -m 0644 $d/tmpfiles.d/fleet.conf /etc/tmpfiles.d/fleet.conf \
 && install -m 0644 $d/polkit/50-fleet-agent.rules /etc/polkit-1/rules.d/50-fleet-agent.rules \
 && install -m 0644 $d/polkit/40-fleet-shell.rules /etc/polkit-1/rules.d/40-fleet-shell.rules \
 && install -m 0644 $d/fleet-agent@.service $d/fleet-env@.service $d/fleet-tool-install@.service /etc/systemd/system/ \
 && install -m 0644 $d/fleetd-systemd.service /etc/systemd/system/fleetd.service \
 && install -m 0644 $d/managed-settings.json /etc/claude-code/managed-settings.json \
 && systemd-sysusers \
 && useradd --create-home --home-dir /home/box --uid 2000 --shell /bin/bash --groups fleet-login box \
 && sed -i 's#/home/user/#/home/box/#g' /etc/tmpfiles.d/fleet.conf /etc/systemd/system/fleetd.service /etc/systemd/system/fleet-agent@.service \
 && systemd-tmpfiles --create \
 && printf 'agent_launcher = "systemd"\njob_group = "fleet-work"\nclaude_bin = "/usr/local/bin/claude-real"\nagent_env_passthrough = ["DISABLE_UPDATES"]\njobs_dir = "/var/lib/fleet/jobs"\n' >/etc/fleetd/config.toml \
 && cat /tmp/deploy/box-config.toml >>/etc/fleetd/config.toml \
 && { echo 'DISABLE_UPDATES=1'; echo 'FLEETD_LOGIN_USER=box'; echo 'FLEETD_LOGIN_GROUP=fleet-login'; echo 'FLEETD_LOGINS_DIR=/home/box/.claude-logins'; } >/etc/swarm/box.env \
 && install -d /etc/systemd/system/fleetd.service.d \
 && printf '[Service]\nPassEnvironment=FLEET_SERVER_URL FLEETD_MANAGED FLEETD_ENROL_URL\n' >/etc/systemd/system/fleetd.service.d/pod-env.conf \
 && rm -rf /tmp/deploy

COPY box-enroll.sh /usr/local/bin/box-enroll.sh
COPY daemon.json /etc/docker/daemon.json
COPY docker-data.sh /usr/local/bin/docker-data.sh
COPY box-bootlog.sh /usr/local/bin/box-bootlog.sh
COPY dockerd.service box-enroll.service docker-data.service box-bootlog.service /etc/systemd/system/
COPY journald-console.conf /etc/systemd/journald.conf.d/console.conf

RUN chmod 0755 /usr/local/bin/box-enroll.sh /usr/local/bin/docker-data.sh /usr/local/bin/box-bootlog.sh \
 && systemctl enable dockerd.service docker-data.service box-enroll.service box-bootlog.service fleetd.service \
 && systemctl mask systemd-resolved.service systemd-timesyncd.service getty.target console-getty.service

STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
