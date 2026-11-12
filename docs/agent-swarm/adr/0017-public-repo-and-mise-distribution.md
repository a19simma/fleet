# Public repo and mise distribution

Status: Accepted

The fleet repo holds fleetd, the Fleet server and the `fleet` CLI. It will be public on GitHub with releases, and Boxes install the binaries through mise. ADR-0005 bakes software into the Template at a pinned, checksummed version, and this ADR says where that version comes from and what the repo may contain.

## Decision

The fleet repo is public. Tagged releases carry prebuilt binaries. The Template build installs the pinned fleetd through the mise `github:` backend.

- **Contents rule.** The repo holds no hostname, tailnet address, private IP, token, credential or private infra detail. That covers code, tests, fixtures, docs, CI files, example configs and git history. Examples use reserved names such as `fleet.example.invalid`.
- **Config.** fleetd and the CLI read the server address and the token from env and files: `FLEET_SERVER_URL`, `FLEET_BOX_NAME`, `FLEET_TOKEN`, `/etc/fleetd/config.toml`. No default points at a real host. The wiring (`/etc/swarm/box.env`, the secrets file, the managed-settings file, the unit file) lives in the private agent-swarm repo. The fleet repo may ship example unit and settings files that use only generic paths.
- **Enforcement.** CI runs a secret scanner and a pattern check for RFC 1918 ranges, the CGNAT range and VPN domain suffixes. The check holds patterns, never real names, since a deny list of private hostnames would leak them.
- **Release assets.** `fleetd` for Linux x86_64 and aarch64 (musl), and `fleet` for macOS aarch64 and Linux x86_64. Each asset is a tarball named with tool, version and target, plus a checksum file. `fleet-server` ships as an OCI image built from the same tag.
- **Install.** The Template build runs `mise use` with the `github:` backend for fleetd at an exact version, and the laptop does the same for `fleet`. The version pin lives in the private repo. An upgrade is still a Template rebuild (ADR-0005).
- **Licence.** Required before the first public push. Not chosen here.

## Unverified

Check before the release pipeline is built, with a researcher run: how the `github:` backend picks one asset when a release holds several tools, whether `asset_pattern` or a per-tool name settles it, how it verifies a checksum or attestation, and its behaviour under GitHub API rate limits during a Template build.

## Consequences

- A committed secret or private name is public once pushed. History rewrite does not undo a clone. The first push needs a full scan, including `docs/phase0/`.
- The private plan and ADRs 0011 to 0017 cite private infra in CONTEXT.md and the agent-swarm repo. They stay there unless sanitized copies move over (plan, open decision 13).
- The server source is public. The shared bearer token (ADR-0014) never depended on secrecy of the code, so auth does not weaken. Security fixes land in public.
- Boxes need outbound access to GitHub at Template build time only, not at runtime.
- A broken release is public and visible. A pinned version limits the blast radius to the next Template build.
- A public issue tracker invites reports that may quote private output. The issue template says to redact.

## Considered and rejected

- **Private repo with private release assets.** A Box would need a GitHub credential to download, a fifth use of a token beyond ADR-0006. It also contradicts the requirement.
- **Build from source in the Template.** Needs a Rust toolchain and minutes of compile in the image, and a differently built binary per rebuild.
- **`cargo:` backend.** Same compile cost. Kept as a fallback only if no release asset fits, per the mise backend order.
- **`aqua:` registry.** Needs an upstream registry change before the first install.
- **`scp` from the laptop.** Not reproducible. Stays a development shortcut (plan, upgrade path).
