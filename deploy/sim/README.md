# Box simulation

Local container run of the box image with a fake `claude` over it (ADR-0127). The harness is `crates/fleet-sim`, the fake is `crates/fake-claude`.

Stub. The overlay `Dockerfile`, `build.sh`, the loopback relay and `box-facts.sh` land in later lanes. The JSON that `box-facts.sh` prints is defined in `box-facts.schema.json` and described below.

## Box facts

`box-facts.sh` runs inside the booted box and prints one JSON document on stdout that validates against `box-facts.schema.json`. The parity test compares it with values it parses from the files under `deploy/`.

| Key | Content | Source in the box |
|---|---|---|
| `schema` | The integer `1`. | constant |
| `arch` | `amd64` or `arm64`. | `dpkg --print-architecture` |
| `users` | `name`, `uid`, `gid`, `groups`, `home`, `shell` per account listed in `sysusers.d` plus `box`. | `getent passwd`, `id -Gn` |
| `groups` | `name`, `gid`, `members` per group in `sysusers.d`. | `getent group` |
| `paths` | `path`, `type`, `mode` (octal string), `owner`, `group`, `link_target` for each path in `tmpfiles.d` and the login dir. | `stat`, `readlink` |
| `units` | `name`, `active_state`, `enabled`, and the properties `User`, `Group`, `SupplementaryGroups`, `ProtectHome`, `BindPaths`. | `systemctl show`, `systemctl is-enabled` |
| `files` | `path` and `sha256` of the installed polkit rules, `managed-settings.json`, `/etc/fleetd/config.toml`, `/etc/swarm/box.env` and the `pod-env.conf` drop-in. | `sha256sum` |
| `packages` | `name` and `version` of each package in `base.Dockerfile`. | `dpkg-query` |
| `claude` | `version`, `binary`, `symlinks` (`claude`, `claude-real` targets). | `readlink`, `/opt/claude/VERSION` |
| `overlay_files` | Paths that differ from the real image. Parity asserts this equals the declared overlay set. | `find` against the image layer list |
