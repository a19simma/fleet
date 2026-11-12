# Worker config and toolchain

Workers should behave like the user's own Claude Code setup, on a Box with a reproducible toolchain.

## Decision

- **User.** `agent`, not root. Claude Code refuses `--dangerously-skip-permissions` as root.
- **Toolchain.** mise with a Box tool list in `box/mise.toml`. Pins are copied from the user's `global.toml`. It omits macOS-only and heavy tools.
- **Dotfiles.** The public repo `https://github.com/a19simma/configs` is cloned to `~/repos/configs` and stowed. Packages: shell, nushell, opencode, tmux, atuin.
- **First boot.** `swarm-firstboot` does a best-effort `git pull --ff-only` and a re-stow. A failed pull does not block the Box.
- **Claude config.** Workers run with the full global config: `CLAUDE.md` from `opencode/AGENTS.md` and `settings.json`. The `settings.json` denies Edit, Write and NotebookEdit. Arrays merge, so the deny stays and workers edit files through python heredocs.
- **Push rule.** ADR-0007.

## Consequences

- Workers follow the same rules as the user, including the terse tone and the file-edit method.
- The config repo is public, so nothing secret may live in it.
- Dotfile changes reach a Box at the next first boot or the next template rebuild. A pull that fails leaves the baked copy.
- The baked `~/.claude/settings.json` contains workmux hooks and plugin and marketplace settings. Unverified, check in Phase 0 on a Box that they work or fail harmlessly.
- The Box tool list can drift from `global.toml`. Refresh the pins at template rebuild.

## Considered and rejected

- **A trimmed worker config.** Two configs diverge, and the user wants the same behaviour.
- **Running as root.** Claude Code blocks `--dangerously-skip-permissions` there.
