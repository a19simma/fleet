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
 && rm /tmp/manifest.json /tmp/claude

ARG BOX_SERVER_URL=
ARG BOX_ENROL_URL=
ARG BOX_ALLOW_PLAINTEXT=

COPY fleetd /usr/local/bin/fleetd
COPY deploy/ /tmp/deploy/

RUN chmod 0755 /usr/local/bin/fleetd \
 && d=/tmp/deploy \
 && install -d /etc/sysusers.d /etc/tmpfiles.d /etc/polkit-1/rules.d /etc/systemd/system /etc/claude-code /etc/swarm /etc/fleetd \
 && install -m 0644 $d/sysusers.d/fleet.conf /etc/sysusers.d/fleet.conf \
 && install -m 0644 $d/tmpfiles.d/fleet.conf /etc/tmpfiles.d/fleet.conf \
 && install -m 0644 $d/polkit/50-fleet-agent.rules /etc/polkit-1/rules.d/50-fleet-agent.rules \
 && install -m 0644 $d/fleet-agent@.service $d/fleet-env@.service $d/fleet-tool-install@.service /etc/systemd/system/ \
 && install -m 0644 $d/fleetd-systemd.service /etc/systemd/system/fleetd.service \
 && install -m 0644 $d/managed-settings.json /etc/claude-code/managed-settings.json \
 && systemd-sysusers \
 && systemd-tmpfiles --create \
 && printf 'agent_launcher = "systemd"\njob_group = "fleet-work"\nclaude_bin = "/usr/local/bin/claude-real"\nagent_env_passthrough = ["DISABLE_UPDATES"]\njobs_dir = "/var/lib/fleet/jobs"\n' >/etc/fleetd/config.toml \
 && cat /tmp/deploy/box-config.toml >>/etc/fleetd/config.toml \
 && { echo 'DISABLE_UPDATES=1'; \
       if [ -n "$BOX_SERVER_URL" ] && [ -n "$BOX_ENROL_URL" ]; then \
         echo "FLEET_SERVER_URL=$BOX_SERVER_URL"; echo 'FLEETD_MANAGED=1'; echo "FLEETD_ENROL_URL=$BOX_ENROL_URL"; \
         if [ "$BOX_ALLOW_PLAINTEXT" = 1 ]; then echo 'FLEETD_ALLOW_PLAINTEXT_CREDENTIALS=1'; fi; \
       fi; } >/etc/swarm/box.env \
 && rm -rf /tmp/deploy

COPY box-enroll.sh /usr/local/bin/box-enroll.sh
COPY daemon.json /etc/docker/daemon.json
COPY docker-data.sh /usr/local/bin/docker-data.sh
COPY dockerd.service box-enroll.service docker-data.service /etc/systemd/system/

RUN chmod 0755 /usr/local/bin/box-enroll.sh /usr/local/bin/docker-data.sh \
 && mkdir -p /etc/systemd/system/multi-user.target.wants \
 && ln -sf /etc/systemd/system/dockerd.service /etc/systemd/system/multi-user.target.wants/dockerd.service \
 && ln -sf /etc/systemd/system/docker-data.service /etc/systemd/system/multi-user.target.wants/docker-data.service \
 && ln -sf /etc/systemd/system/box-enroll.service /etc/systemd/system/multi-user.target.wants/box-enroll.service \
 && ln -sf /etc/systemd/system/fleetd.service /etc/systemd/system/multi-user.target.wants/fleetd.service \
 && systemctl mask systemd-resolved.service systemd-timesyncd.service getty.target console-getty.service

STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
