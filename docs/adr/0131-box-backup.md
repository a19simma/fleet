# Box backup

Status: Proposed 2026-11-27. Not built. Amends 0013 (the sealed store gains a backup table and key), 0087 (route B invariants 3 and 4) and 0090 (credentials and the server). Builds on 0040, 0091, 0105 and 0116.

## Context

A Managed Box keeps the User's Claude logins on its home volume `home-<box id>` (ADR-0091). The login lives nowhere else, so a lost volume, a deleted box or a failed roll (ADR-0130) costs the User every sign-in, and each one is a browser round trip through `fleet box setup`.

On 2026-11-27 the maintainer decided that the server holds an encrypted backup of the login files and can restore it into a new box. The server holds the decrypt key. The maintainer accepted that this ends the route B promise that fleet never stores Claude tokens server-side (ADR-0087). Fleet is closed pre-alpha, so the accepted risk covers no real user. The trigger for written approval from Anthropic stays as ADR-0087 states it.

## Decision

- **Scope.** The backup holds the files of the User's Claude logins: `~/.claude-logins/<name>/` and the `.claude*` files in the box home. It holds nothing else from the home volume. Slice 1 is scope A, login files only.
- **Operations.** Backup and restore are manual in slice 1. A backup is taken from a running box and restored into a new box of the same User. Restore on create is wanted and deferred.
- **Retention.** Deleting a box keeps its backups. A purge command removes them. Inferred, not part of the design: the purge is per User and per box name.
- **Key.** cert-manager generates an ECDSA P-256 key into Secret `fleet-backup` (`infra/backup-issuer.yaml`, `infra/backup-certificate.yaml`). The Deployment mounts it read-only at `/etc/fleet/backup-key` and sets `FLEET_BACKUP_KEY_DIR`. The mount is optional, so the pod starts without it and backup stays off. The key is separate from the master key of ADR-0040, so a master key rotation does not touch backups.
- **Storage.** Postgres holds the encrypted backup in its own table. It is not a `credentials` row: it has no `kind`, no per-Job read and no `credential_use` audit row per Job. Inferred, not part of the design: a separate audit row records each backup, restore and purge. The server crate lane fixes the table, the cipher and the RPCs.
- **Custody.** The server pod holds the key and can read every backup. This is the same limit as ADR-0040: the design protects DB dumps and read-only SQL, not a compromised server pod.

## Alternatives rejected

- **age with a user-held key.** The server could not read the backup, which keeps route B whole. The User would have to keep a key and a lost key loses the logins, which is the failure this ADR removes. Restore into a new box would need the key on the CLI side every time.
- **A server pod that holds the backups.** A second workload with its own storage, network policy and upgrade path, for the same trust as the server.
- **LVM snapshot of the home volume.** It ties the backup to the node that holds the volume group, so a lost node loses both. It copies the whole home, not only the logins, and it cannot restore into a box on another node.
- **ESO or Vault key.** The master key already uses external-secrets, but a P-256 key cannot come from its Password generator, and Vault is a new dependency. cert-manager already makes the VAPID key (ADR-0129).
- **Whole-home backup in Postgres.** A home holds repositories and caches. The size and the blast radius of a leak grow with no gain for the login problem.

## Consequences

- Route B no longer holds in full. Fleet stores Claude login files, encrypted, and the server can decrypt them. ADR-0087, ADR-0090 and the research plan carry an amendment line.
- A user who deletes a box still has their login material on the server until they purge. The purge command is the only removal path in slice 1.
- Key loss: Secret `fleet-backup` is the only copy of the key. If it is deleted or cert-manager mints a new key, every backup is unreadable for good and the Users sign in again. The README tells the operator to back the Secret up by hand and never rotate it. There is no re-key path.
- A restored login is a copy of a refresh token. Two boxes running it can invalidate each other's token, the unverified clash of ADR-0087. Not tested against a real `claude`.
- Own boxes (ADR-0105) are out of scope: fleetd on user hardware still never uploads `.credentials.json`.
