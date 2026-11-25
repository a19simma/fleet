# Box simulation spike: does the box image boot systemd in docker?

Date: 2026-11-25. Question from the handoff: does the box image's systemd boot as PID 1 in a privileged container on the Mac (arm64, colima), amd64 under emulation first, then arm64.

## Host

The lane ran on a Linux aarch64 host (kernel 6.8, docker 26.1.5, runc, cgroup v2), not the Mac. There is no colima. `/proc/sys/fs/binfmt_misc` has no qemu entry. The Mac result is therefore not measured.

## amd64 under emulation

`docker run --platform linux/amd64 alpine uname -m` failed in 2.6 s with `exec /bin/uname: exec format error`. Emulation is absent on this host, so the box image cannot start as amd64 here. This says nothing about qemu or Rosetta on colima.

## arm64, native

The package list of `deploy/sandbox/image/base.Dockerfile` built on `ubuntu:24.04` arm64 in 13.8 s (image `spike-base`, systemd, dbus, polkitd and the rest). It ran with `docker run --privileged --cgroupns=host --tmpfs /run --tmpfs /tmp spike-base /sbin/init`.

| Measure | Value |
|---|---|
| `systemctl is-system-running` | `degraded` within the first poll slice |
| `systemd-analyze` | `Startup finished in 1.190s (userspace)`, `graphical.target reached after 1.155s` |
| Failed units | `sys-kernel-config.mount`, `sys-kernel-debug.mount`, `sys-kernel-tracing.mount` |

The failed mounts are container artifacts: the kernel filesystems are not mountable in this container. The `degraded` state comes from them alone.

## Not measured

- The full box image. `download.docker.com` returned 403 from this host, so the arm64 Docker static tarball could not be fetched or checksummed, and the pinned base image on the private registry was not pulled. The units `fleetd`, `dockerd`, `docker-data`, `box-enroll` and `box-bootlog` were not booted.
- amd64 under qemu or Rosetta on colima.
- A Mac with colima at all.

## Result

Native arm64 boots systemd as PID 1 in about 1.2 s. Emulated amd64 is unavailable here and unmeasured on the Mac. The `TARGETARCH` change went in (ADR-0127). Two follow-ups need the Mac or network access: the arm64 Docker tarball sha256 (`DOCKER_SHA256_ARM64`), and a boot of the full image.
