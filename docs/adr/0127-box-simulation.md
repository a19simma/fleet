# Box simulation

Status: Proposed 2026-11-25. Skeleton only: `crates/fleet-sim` holds the harness interface, `crates/fake-claude` and `deploy/sim/` are stubs, and the arm64 build switch is in the image files. Nothing boots the simulation yet. Builds on 0087, 0088, 0092, 0107 and 0113. Amends none.

## Context

The journey test in `crates/fleetd/tests/spawn/journey_box_setup.rs` stands in for the cluster with an in-process server, `FakePlatform`, an in-process fleetd, a fake `claude` and a local PTY. It does not cover Kata, Cilium, real systemd, or the group, setgid and `systemd-run` setup of the box image. Those are the parts that failed in the cluster (see `docs/e2e-local-runbook.md`). Process-level fakes cannot show uids, groups, `ProtectHome=tmpfs`, `BindPaths` or polkit rules.

The real server cannot take a fake platform: `main.rs` wires `KubePlatform`, and `FakePlatform` is `test-support` only. A harness that composes the server library, as the journey rig does, can.

## Decision

- **Real image, claude-only overlay.** The simulation runs the real box image from `deploy/sandbox/image/Dockerfile`. One overlay layer in `deploy/sim/` replaces the binary at `/opt/claude/<version>/claude` with Fake Claude, adds scenario files under `/etc/fake-claude/` and adds a loopback relay unit. The `claude` and `claude-real` symlinks stay identical. Parity asserts that the overlay file list is exactly that set.
- **Real server, real CLI.** `fleet-server` runs in-process on Postgres 17. The `fleet` binary runs as a subprocess under a PTY with `FLEET_SERVER_URL` and `FLEET_CLIENT_TOKEN`.
- **`DockerPlatform`.** It implements `BoxPlatform` and translates the output of `spec::pod()` into `docker run`: privileged, limits, env, `/run` and `/tmp` as tmpfs, the enrol token bind-mounted read-only, `/home/box` as a bind of an empty directory. The translator matches every `Container` and `Volume` field and fails on an unknown one, so a new field in `pod()` breaks the simulation.
- **Parity from repo files.** `crates/fleet-sim/tests/parity.rs` parses expected values from `deploy/` (sysusers, tmpfiles, unit files, polkit rules, `deploy/box/config.toml`, the Cilium policy) and compares them with facts read from the booted box (`deploy/sim/box-facts.schema.json`) and `docker inspect`. A fact with no cluster evidence goes on an explicit `UNVERIFIED` list that the test prints.
- **Local only.** The suite is `#[ignore]` and runs through `mise run it:sim`, as `it:linux` does. CI comes later.
- **Local git server.** The harness serves a bare repo over smart HTTP with `git http-backend`, so jobs clone and push as they do against Forgejo. A Forgejo container is a later lane behind the same `GitServer` interface. `file://` is not used.
- **Loopback relay.** fleetd refuses plaintext off loopback, and a container cannot reach the host over loopback. A `sim-relay` unit in the box listens on loopback and forwards to the docker host. The pod URLs in the simulation are `http://127.0.0.1:<port>`. This is a declared deviation. fleetd and the product gain no CA setting.
- **Fake Claude.** A std-only Rust crate (`crates/fake-claude`, `publish = false`, dist off), built with the zigbuild musl pattern of fleetd. A prompt marker `[[fake:<name>]]` selects a scenario file. A contract test in the crate runs the fake through the real fleetd parsers (`auth_signal::classify`, `login::classify`, `ask::init_reports_failure`, `ask_mcp::serve`), so a parser change fails the fake's tests.
- **Asks.** The simulation sets `ask_enabled`. The cluster image does not (`config.rs` default false, not set in `deploy/box/config.toml`). The answer client is a gRPC call to `FleetAsks.AnswerAsk` with the per-user token, and keeps the direct call although `fleet ask answer` exists. The parity test fails once the cluster config enables asks, so the entry closes itself.
- **Architecture.** `deploy/sandbox/image/Dockerfile`, `deploy/sandbox/Dockerfile.fleetd` and `deploy/sandbox/build-image.sh` take `TARGETARCH`, default `amd64`, so the image builds natively on an arm64 host. The amd64 build and the push path are unchanged in effect. `BOX_ARCH=arm64` builds a `-arm64` tag and refuses `--push`. The arm64 Docker static tarball has no pinned checksum yet: `DOCKER_SHA256_ARM64` is empty and the build fails until it is set. `BASE_IMAGE` overrides the pinned base for a local arm64 base build.

## Non-parity register

Known differences between the simulation and the cluster. The parity test prints this list. An entry leaves it only with a code or config change.

| Item | Difference |
|---|---|
| Kata microVM | The simulation is a privileged runc container. Kernel, vsock, virtio-fs and guest sizing are not reproduced. Parity covers image and userland. |
| Cilium egress | An iptables emulation from the same YAML checks CIDR and port intent. FQDN rules and `egressDeny` precedence stay unverified. |
| Admission policy CEL | Not evaluated. `pod()` output is checked against its golden JSON only. |
| Projected token | A test-signed JWT with the same claims. The kubelet's real claims are unverified. |
| Server URL and TLS | http over a loopback relay, not https and DNS. |
| `/dev/docker-data` and `dockerd` | A loop device is not available on every docker host. The simulation masks `docker-data` and `dockerd`, so Docker-in-job tests cannot run. |
| Home mount owner and mode | Unknown in the cluster. The simulation shows a root-owned empty bind. |
| Architecture | The cluster image is amd64. A simulation on an arm64 host runs the arm64 build. |
| Asks | Enabled in the simulation, off in the cluster. |
| Real `claude` output | Prompt text, `auth status` JSON, `loginExpiresAt` unit and the exit code on a 401 are inferred. Only `smoke-success.jsonl` is captured from claude 2.1.289. A green run shows fleetd matches the fake. |
| Node effects | Disk loss, scheduling and quota are out of scope. |
| Timing | Boot and cold start differ. Tests use wide bands and an outer timeout. |

## Alternatives rejected

- **Extend the journey test.** It stays process-level and cannot show the systemd and user setup that fails in the cluster.
- **Emulated amd64 on an arm64 host.** The spike (`docs/research/box-sim-spike.md`) found no emulation on the Linux arm64 host it ran on, and the Mac result is not measured. A native build avoids the dependency.
- **A `file://` git remote.** It skips the HTTP clone and push path jobs use.
- **A CA setting in fleetd.** It adds product surface for a test need.
- **A shell fake of `claude`.** The image has no python and sh with jq cannot speak the MCP ask protocol.

## Consequences

- The release image files carry the arch switch. CI builds the amd64 default and catches a regression.
- A change to `spec::pod()`, the unit files or the tmpfiles rules fails the parity test until the simulation follows.
- The suite proves fleetd and the box setup against Fake Claude. It does not prove behaviour of Anthropic's `claude`.
