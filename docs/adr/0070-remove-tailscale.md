# Remove Tailscale from the Box template and all Boxes

Status: Proposed 2026-11-12. Written, not run: the template build and the first-boot unit install no Tailscale, and the strip script removes it from live Boxes. Not built: the strip run on the live Boxes and the template rebuild. Supersedes the Tailscale parts of ADR-0001, 0002, 0004, 0005, 0006, 0009 and 0010 of the swarm series in `docs/agent-swarm/adr/`. Builds on 0013 and 0014.

## Context

Boxes joined a tailnet at first boot with an OAuth client secret baked into the template. The laptop reached them by tailnet name and listed them from the tailnet peer list. Since ADR-0013 and ADR-0014 nothing in fleetd, the server, the proto or the CLI depends on Tailscale: fleet traffic uses the server URL and bearer tokens, and `fleet list` reads from the server (ADR-0015). The Boxes and the laptop share the LAN. The user decided that the LAN suffices.

## Decision

- **Template.** `template-build.nu` installs no Tailscale, bakes no `/etc/swarm/tailscale-key` and removes no tailnet state. The OAuth client secret leaves the template image.
- **First boot.** `swarm-firstboot` joins nothing. A marker file `/var/lib/swarm/firstboot.done` replaces the `tailscaled.state` guard, so the unit still runs once per clone. The template never runs the unit, so the marker is absent in the image.
- **Live Boxes.** `deploy/template/scripts/strip-tailscale.nu` updates Boxes in place. Per Box it aborts when a job unit or a `claude` process runs, then runs `tailscale logout`, disables `tailscaled`, purges the package, removes the apt source, the keyring, `/var/lib/tailscale` and `/etc/swarm/tailscale-key`, writes the marker and installs the new first-boot unit and script. In apply mode the unit and script go first, so a lost ssh session leaves a Box that will not rejoin. It defaults to a dry run and refuses a tailnet address. Boxes are not recreated and no backup is taken.
- **Reaching a Box.** By its LAN address or a name the laptop resolves on the LAN. `enroll.nu` and ssh take that name. The repo keeps no address list. Inferred, not part of the design: a DHCP reservation or an ssh config entry per Box carries the name. The operator picks one.
- **Tailnet admin.** The `tag:agent-box` ACL tag, the OAuth client and the Box nodes in the Tailscale admin console are removed by hand. No script does it.

## Superseded parts

| ADR | Part superseded |
|---|---|
| 0001 | `tailscaled.state` removal from the image cleanup list |
| 0002 | Boxes reached by Tailscale hostname, the `--hostname="$(hostname)"` join, "ssh and the peer check use Tailscale names, never LAN IPs"; the "before Tailscale exists" reason for the static Build VM address (the address stays) |
| 0004 | Ephemeral Tailscale keys expiring removed nodes |
| 0005 | Tailscale in the baked contents, the Tailscale section, the peer-list verification, the OAuth secret in the leaked-image list, "one `tailscale up`" and the peer-list reason against post-boot push |
| 0006 | The Tailscale row, section and tag mitigation; Box credentials are the PAT and the Claude token |
| 0009 | Peer listing with `tailscale status`, the ACL question 5, the picker working only on the tailnet; the ssh poll goes by LAN name |
| 0010 | Hostname check against the Tailscale peer name, "found by Tailscale name" |

## Consequences

- No access to a Box from outside the LAN until a VPN is added again.
- One credential less in the template image.
- A Box with an old `swarm-firstboot` would try `tailscale up` after the strip. The strip script installs the new unit and script to prevent it.
- Boxes 3 and up are linked clones of Template 199 (`thin_from = 3` in `tofu/boxes/main.tf`). A rebuilt template reaches only new clones. Existing Boxes change through the strip script. Inferred, not part of the design: Proxmox refuses to delete or overwrite a template that has linked clones, so the rebuild is sequenced by the operator.

## Alternatives rejected

- **Keep Tailscale for ssh only.** Keeps the OAuth secret in the image and one more daemon on every Box for access the LAN already gives.
- **Recreate the Boxes.** Costs a clone and a re-enroll with a new per-Box token (ADR-0069) per Box, and drops the work and state on each Box, for no gain over the in-place strip.
