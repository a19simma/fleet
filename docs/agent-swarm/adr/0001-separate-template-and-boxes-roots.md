# Separate template and boxes OpenTofu roots

Status: Superseded in part by [ADR 0073](../../adr/0073-remove-tailscale.md): the `tailscaled.state` removal from the image cleanup.

The swarm needs one image-backed Template and a variable number of Boxes. A single root would put the image download, which needs node-level privileges, in the same apply as every Box.

## Decision

Two OpenTofu roots, each with local gitignored state.

- **`tofu/boxes-template`.** Downloads the Debian 13 cloud image and creates VM 199 as a normal started VM, the Build VM. User `agent`, static IP `192.168.1.89`, MAC `BC:24:11:00:01:89`, key from `~/.ssh/id_ed25519.pub`. Its image file is named `agent-debian-13-*.qcow2`. It must not share paas's image file: the bpg `proxmox_download_file` resource replaces files by default, so a shared name lets one root overwrite the other's image. The root ignores changes to `started` and `template`, so converting the VM does not plan a change.
- **`scripts/template-build.nu`.** Run through `swarm:template-build`. It provisions the Build VM over ssh, cleans the image (cloud-init clean, `machine-id` truncated, ssh host keys removed, `tailscaled.state` removed) and runs `qm template 199` as root on `pve`. ADR-0005 covers what the build installs.
- **`tofu/boxes`.** Full-clones Template 199 once per Box. It holds no image resource.
- **Rebuild.** Destroy VM 199 and repeat the template root and the build script.

## Consequences

- A `box_count` change cannot plan a change to the Template, and the reverse.
- The Template root runs rarely and needs the broader token (ADR-0003). The boxes root runs often and needs the narrow one.
- The boxes root depends on VM 199 existing as a Template. Apply the Template root, then run the build script, then apply the boxes root.
- Converting to a Template happens outside OpenTofu, through ssh to `pve`. The template root cannot reproduce that step.
- Two state files to keep. Neither is committed.

## Considered and rejected

- **Import the image per VM.** Each Box downloads or imports its own copy. Slower, spends disk per Box, and needs the image privileges on every apply.
- **One root for both.** One apply could replace the image under running clones, and the Box token would need node-level rights.
