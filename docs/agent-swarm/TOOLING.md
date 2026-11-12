# Tooling

| Task | What it runs | Status |
|---|---|---|
| `swarm:template` | `tofu -chdir=tofu/boxes-template <args>`, local state. Token from `PROXMOX_VE_API_TOKEN`, else `~/.config/agent-swarm/template-token`. Reads the ssh public key variable (`~/.ssh/id_ed25519.pub`). Creates VM 199 as the started Build VM | planned (not applied) |
| `swarm:template-build` | `nu scripts/template-build.nu` provisions VM 199 over ssh, cleans it, converts it to a template. Reads `~/.config/agent-swarm/{claude-token,tailscale-key,github-token}` | planned |
| `swarm:boxes` | `tofu -chdir=tofu/boxes <args>`, local state. Token from `~/.config/agent-swarm/boxes-token` (`swarm@pve!boxes`). Full-clones Template 199 into `box_count` Boxes (default 1, max 10) | planned |
