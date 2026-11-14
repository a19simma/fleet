# Fixed VM ID range, static template IP

Status: Superseded in part by [ADR 0073](../../adr/0073-remove-tailscale.md): Boxes reached by Tailscale hostname, the tailnet join with `--hostname`, and "ssh and the peer check use Tailscale names".

The bpg provider allocates VM IDs under a lock that does not span provider instances. Two roots applying near each other can pick the same ID. `pve` is shared with paas, which owns 171-173 and 180.

## Decision

The swarm owns a fixed VM ID range. Each root assigns IDs itself. Only the template has a static IP.

- **IDs.** Template 199. Boxes 200-209.
- **Template build address.** The Build VM, VM 199 before conversion, keeps the static IP `192.168.1.89` and MAC `BC:24:11:00:01:89`. `scripts/template-build.nu` ssh-es to it before Tailscale exists, so it needs a known address (ADR-0001).
- **Box addresses.** Boxes use DHCP, with no fixed IP range. The laptop reaches a Box by its Tailscale hostname `box-<n>`.
- **Box hostname.** The boxes root sets a unique cloud-init hostname `box-<n>` per clone. `swarm-firstboot` joins the tailnet with `--hostname="$(hostname)"`, so a clone without its own hostname would register under the template's name.
- **MAC.** Each Box keeps the deterministic MAC `BC:24:11:00:01:<n>`, optional. It only keeps the router lease stable for debugging. To verify in Phase 0 (applies to `.89` too): Proxmox must accept a decimal-looking octet as a MAC byte.
- **Cap.** A validation on `box_count` rejects values above 10.
- **Scale-down order.** Boxes come from `for_each` over a set of ints, not `count`. Lowering `box_count` removes the highest `n` first and leaves the others untouched.

## Consequences

- No ID collision between roots or with paas, as long as nobody else uses 199-209. Nobody else may use `192.168.1.89`.
- Raising the cap past 10 needs a new range and a new ADR.
- The router DHCP pool must have room for up to 10 Boxes.
- ssh and the peer check use Tailscale names, never LAN IPs.
- Only the template is static. Box LAN addresses can change.

## Considered and rejected

- **Provider-allocated IDs.** The lock gap allows collisions across roots.
- **`count`.** Removing a middle index would shift every later Box.
