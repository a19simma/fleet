# Bake software and secrets into the template

Status: Amended in part by [ADR 0074](../../adr/0074-fleetd-baked-into-the-template.md) (fleetd baked into the template). Superseded in part by [ADR 0073](../../adr/0073-remove-tailscale.md): Tailscale in the baked contents, the Tailscale section, the peer-list verification and the OAuth secret.

A Box must be ready to run a Job minutes after `tofu apply`, with Claude Code, the toolchain, pueue, Tailscale and credentials already in place. The provider cannot upload cloud-init snippets without ssh from Tofu to `pve`, and the Tofu token has no such access.

## Decision

Software and secrets are baked into Template VM 199.

- **Build.** The template root creates VM 199 as a normal started VM. `scripts/template-build.nu` (`swarm:template-build`) installs everything over ssh, cleans the image and runs `qm template 199` (ADR-0001).
- **Contents.** Claude Code at a pinned version, the mise toolchain, pueue, Tailscale, the dotfiles and the credentials (ADR-0006, ADR-0008).
- **Tailscale.** Installed from apt with the version held. `tailscaled` is disabled and the image holds no node state. The `swarm-firstboot` systemd unit runs once per clone: `tailscale up --auth-key='<OAuth client secret>?ephemeral=true&preauthorized=true' --advertise-tags=tag:agent-box --hostname=<vm name> --ssh` (ADR-0006). The hostname comes from cloud-init, which sets the VM name `box-N`.
- **pueue.** v4.0.4 musl binaries from the GitHub release, checked against the sha256 in the release API `digest` field. A user systemd unit with linger runs the daemon. `pueue parallel` is set through the CLI and defaults to 1. `pueue wait --status success` exits 1 on a failed task. The default `pueue wait` exits 0.
- **Verification.** From the laptop, `tailscale status --json | jq` filters `Peer` entries whose `HostName` starts with `box-`, then checks `Online` is true and `Tags` holds `tag:agent-box`. No ssh from Tofu is involved.
- **Rotation.** A credential change means rebuilding the template and re-cloning the Boxes. Running Boxes keep the old values.
- **Source of secrets.** Files on the laptop in `~/.config/agent-swarm/`, mode 600. Secrets never go in git or in Tofu state.

## Consequences

- Secrets are baked into the template image and readable by root and group `agent` on every Box. A leaked image or a compromised Box exposes the Claude token, the Tailscale OAuth client secret and the GitHub PAT.
- Every software or credential change costs a template rebuild.
- A Box is usable after boot plus one `tailscale up`. Nothing installs at first boot except the join and a best-effort dotfiles pull (ADR-0008).
- A stale ephemeral node with the same name can make the new node register as `<name>-1`. ADR-0004 covers the check.

## Considered and rejected

- **Cloud-init snippets.** The provider uploads snippets over ssh to `pve`, which the Tofu token does not have. Adding ssh from Tofu widens the swarm's access to the shared host.
- **Post-boot push over ssh.** Tofu provisioners or a script would push software and secrets to each Box. It needs provider ssh or a reachable Box before verification, and the laptop already sees whether a Box joined through the Tailscale peer list.
