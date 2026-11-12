#!/bin/sh
set -eu
repo="$HOME/repos/configs"
cd "$repo"
mkdir -p "$HOME/.config/nushell" "$HOME/.config/opencode" "$HOME/.claude" "$HOME/.config/tmux" "$HOME/.config/atuin"
stow -t "$HOME/.config/nushell" nushell --adopt
rm -f "$HOME/.config/opencode/AGENTS.md"
stow -t "$HOME/.config/opencode" opencode --adopt
stow -t "$HOME/.config/tmux" tmux --adopt
stow -t "$HOME/.config/atuin" atuin --adopt
stow --ignore='^\.bashrc$' --ignore='^\.zshrc$' -t "$HOME" shell
test -f "$HOME/.claude/settings.json" || exit 1
ln -sf "$repo/opencode/AGENTS.md" "$HOME/.config/opencode/AGENTS.md"
ln -sf "$HOME/.config/opencode/AGENTS.md" "$HOME/.claude/CLAUDE.md"
rm -rf "$HOME/.claude/agents"
mkdir -p "$HOME/.claude/agents"
for f in "$repo"/opencode/agents/*.md; do ln -sf "$f" "$HOME/.claude/agents/"; done
ln -sfn "$HOME/.config/opencode/commands" "$HOME/.claude/commands"
ln -sfn "$HOME/.config/opencode/skills" "$HOME/.claude/skills"
