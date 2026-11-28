ARG BASE_IMAGE=harbor.simonmalm.com/fleet/fleet-box-base@sha256:5c8f07e8b13f60e48fcd185240eec11902d248a913e23e7998f1d11211fa945e

FROM ${BASE_IMAGE}

ARG TARGETARCH=amd64
ARG DOCKER_VERSION=29.9.3
ARG DOCKER_SHA256_AMD64=3fb5d1f13014c18cc54945bc177c58a9056a482dada031e17d12cf2e6922c973
ARG DOCKER_SHA256_ARM64=
ARG CLAUDE_VERSION=2.1.289
ARG RUST_VERSION=1.99.0
ARG RUSTUP_VERSION=1.29.3
ARG RUSTUP_SHA256_AMD64=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
ARG RUSTUP_SHA256_ARM64=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282
ARG MISE_VERSION=2026.11.14
ARG MISE_SHA256_AMD64=6fa596291e9758106f761fea4f8e7fac6c3e7ff4714d5c0b9a76e16068db14f6
ARG MISE_SHA256_ARM64=7bd3b2d5ffff077a7662ba186c09600e5b40c1eee9df0c264ed67642ce0a8698
ARG NEXTEST_VERSION=0.9.152
ARG NEXTEST_SHA256_AMD64=d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a
ARG NEXTEST_SHA256_ARM64=ca1f81a5b86533eb45ab97e0064aa88e925e53aab9a698ca6331a7cad1f85f07

RUN case "${TARGETARCH}" in \
      amd64) docker_arch=x86_64; docker_sha="${DOCKER_SHA256_AMD64}" ;; \
      arm64) docker_arch=aarch64; docker_sha="${DOCKER_SHA256_ARM64}" ;; \
      *) echo "unsupported TARGETARCH ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
 && [ -n "$docker_sha" ] || { echo "no docker sha256 for ${TARGETARCH}" >&2; exit 1; } \
 && curl -fsSL -o /tmp/docker.tgz "https://download.docker.com/linux/static/stable/${docker_arch}/docker-${DOCKER_VERSION}.tgz" \
 && echo "${docker_sha}  /tmp/docker.tgz" | sha256sum -c - \
 && tar -xzf /tmp/docker.tgz --strip-components=1 -C /usr/local/bin \
 && rm /tmp/docker.tgz

RUN case "${TARGETARCH}" in amd64) platform=linux-x64 ;; arm64) platform=linux-arm64 ;; *) exit 1 ;; esac \
 && base="https://downloads.claude.ai/claude-code-releases/${CLAUDE_VERSION}" \
 && curl -fsSL -o /tmp/manifest.json "$base/manifest.json" \
 && curl -fsSL -o /tmp/claude "$base/$platform/claude" \
 && sum="$(tr -d ' \t\r\n' </tmp/manifest.json | sed -n "s/.*\"$platform\":{[^}]*\"checksum\":\"\([0-9a-f]\{64\}\)\".*/\1/p")" \
 && [ -n "$sum" ] && echo "$sum  /tmp/claude" | sha256sum -c - \
 && install -d /opt/claude/${CLAUDE_VERSION} \
 && install -m 0755 /tmp/claude /opt/claude/${CLAUDE_VERSION}/claude \
 && echo "${CLAUDE_VERSION}" >/opt/claude/VERSION \
 && ln -sfn /opt/claude/${CLAUDE_VERSION}/claude /usr/local/bin/claude-real \
 && ln -sfn /opt/claude/${CLAUDE_VERSION}/claude /usr/local/bin/claude \
 && rm /tmp/manifest.json /tmp/claude

RUN case "${TARGETARCH}" in \
      amd64) arch=x86_64; rustup_sha="${RUSTUP_SHA256_AMD64}"; nextest_sha="${NEXTEST_SHA256_AMD64}" ;; \
      arm64) arch=aarch64; rustup_sha="${RUSTUP_SHA256_ARM64}"; nextest_sha="${NEXTEST_SHA256_ARM64}" ;; \
      *) echo "unsupported TARGETARCH ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
 && triple="${arch}-unknown-linux-gnu" \
 && curl -fsSL -o /tmp/rustup-init "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${triple}/rustup-init" \
 && echo "${rustup_sha}  /tmp/rustup-init" | sha256sum -c - \
 && chmod 0755 /tmp/rustup-init \
 && RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo /tmp/rustup-init -y --no-modify-path --profile minimal \
      --default-toolchain "${RUST_VERSION}" -c clippy -c rustfmt \
 && ln -sfn "/opt/rust/rustup/toolchains/${RUST_VERSION}-${triple}" /opt/rust/toolchain \
 && for bin in cargo rustc rustdoc rustfmt cargo-fmt cargo-clippy clippy-driver; do ln -sfn "/opt/rust/toolchain/bin/$bin" "/usr/local/bin/$bin"; done \
 && curl -fsSL -o /tmp/nextest.tgz "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/cargo-nextest-${NEXTEST_VERSION}-${triple}.tar.gz" \
 && echo "${nextest_sha}  /tmp/nextest.tgz" | sha256sum -c - \
 && tar -xzf /tmp/nextest.tgz -C /usr/local/bin cargo-nextest \
 && chmod -R a+rX,go-w /opt/rust \
 && rm /tmp/rustup-init /tmp/nextest.tgz \
 && /usr/local/bin/cargo --version \
 && /usr/local/bin/cargo-nextest --version

RUN case "${TARGETARCH}" in \
      amd64) platform=linux-x64; mise_sha="${MISE_SHA256_AMD64}" ;; \
      arm64) platform=linux-arm64; mise_sha="${MISE_SHA256_ARM64}" ;; \
      *) echo "unsupported TARGETARCH ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
 && curl -fsSL -o /tmp/mise "https://github.com/jdx/mise/releases/download/v${MISE_VERSION}/mise-v${MISE_VERSION}-${platform}" \
 && echo "${mise_sha}  /tmp/mise" | sha256sum -c - \
 && install -d -m 0755 -o root -g root /usr/local/libexec/fleet \
 && install -m 0755 -o root -g root /tmp/mise /usr/local/libexec/fleet/mise \
 && rm /tmp/mise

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
 && useradd --create-home --home-dir /home/box --uid 2000 --shell /bin/bash --groups fleet-login,fleet-log box \
 && sed -i 's#/home/user/#/home/box/#g' /etc/tmpfiles.d/fleet.conf /etc/systemd/system/fleetd.service /etc/systemd/system/fleet-agent@.service \
 && systemd-tmpfiles --create \
 && printf 'agent_launcher = "systemd"\njob_group = "fleet-work"\nclaude_bin = "/usr/local/bin/claude-real"\nagent_env_passthrough = ["DISABLE_UPDATES"]\nask_enabled = true\njobs_dir = "/var/lib/fleet/jobs"\n' >/etc/fleetd/config.toml \
 && printf 'tool_cache_uid = %s\n' "$(id -u fleet-job)" >>/etc/fleetd/config.toml \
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
