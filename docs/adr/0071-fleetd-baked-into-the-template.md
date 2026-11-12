# fleetd baked into the template through install.sh

Status: Proposed 2026-11-12. Built: `install.sh` leaves `/etc/swarm/secrets.env` alone and takes `--root`, with a shell test. Written, not run: `template-build.nu` step 3. Not built: a template rebuild with the step and the v0.4.4 release. Amends 0005 of the swarm series. Builds on 0017, 0047 and 0069.

## Context

A new Box had no fleetd until an operator ran `install.sh` on it, so every `tofu apply` needed a second manual pass. `install.sh` installs the binary and the systemd files, writes `/etc/fleetd/config.toml`, enables `fleetd` and does not start it. Enrolling a Box writes its per-Box token and starts the service (ADR-0069).

## Decision

- **Step.** `template-build.nu` step 3 downloads `install.sh` from the release at a pinned tag and runs it with `--base-url`, `--repo` and `--tag`. No token and no enrollment. The step fails unless `fleetd` is enabled and not active. The tag, base URL and releases repo are constants at the top of the script.
- **Pin.** The script pins a tag. `install.sh` accepts only `vX.Y.Z`. fleetd updates itself after the first start (ADR-0047), so the pin sets the first-boot version only.
- **Order.** The step runs after the apt step, which supplies `curl` and refreshes the package index for `polkitd`, and before step 7 creates `/etc/swarm/secrets.env`.
- **secrets.env.** `install.sh` no longer chowns or chmods `/etc/swarm/secrets.env`. The file holds `CLAUDE_CODE_OAUTH_TOKEN` and stays `root:agent` at mode 0640. systemd reads it as root for `EnvironmentFile=` in `fleetd-systemd.service`, so fleetd does not need ownership. Before v0.4.4, `install.sh` changed the owner to `fleetd` and the mode to 0600 and locked `agent` out of the token. The tag pinned in the build is v0.4.3, which still has that code. The step order keeps v0.4.3 away from the file. Inferred, not part of the design: a pin to v0.4.4 follows its release.
- **Test seam.** `install.sh --root <dir>` prefixes every destination path. `deploy/box/test-install.sh` runs it with stubbed system commands.
- **Clone identity.** The image holds no token and no fleetd state. Each clone is enrolled with `tofu/enroll` (ADR-0069).

## Consequences

- A fresh clone has fleetd enabled and idle until enrolled.
- The template build needs network access to the releases host and the public releases repo.
- Unverified: `install.sh` enables `fleetd`, so the unit starts at the boot of every clone before enrollment. The unit has `Restart=always`. Whether `fleetd serve` without a token exits or idles is not checked. If it exits, an unenrolled clone loops until enrolled.

## Alternatives rejected

- **Install at first boot.** Needs network and the pinned tag on every clone and delays the first job.
- **`latest` lookup.** `install.sh` has no such mode, and a lookup makes the template build non-reproducible.
