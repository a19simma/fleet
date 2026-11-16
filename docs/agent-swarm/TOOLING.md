# Tooling

| Task | What it runs | Status |
|---|---|---|
| `swarm:template` | `tofu -chdir=tofu/boxes-template <args>`, local state. Token from `PROXMOX_VE_API_TOKEN`, else `~/.config/agent-swarm/template-token`. Reads the ssh public key variable (`~/.ssh/id_ed25519.pub`). Creates VM 199 as the started Build VM | planned (not applied) |
| `swarm:template-build` | `nu scripts/template-build.nu` provisions VM 199 over ssh, cleans it, converts it to a template. Reads `~/.config/agent-swarm/{claude-token,github-token}` | planned |
| `swarm:boxes` | `tofu -chdir=tofu/boxes <args>`, local state. Token from `~/.config/agent-swarm/boxes-token` (`swarm@pve!boxes`). Clones Template 199 (Boxes 1 and 2 full, 3 and up linked) into `box_count` Boxes (default 1, max 10) | planned |
