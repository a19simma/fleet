# Box backup

Status: Proposed 2026-11-27. Built on the server side: migration `0083`, `FleetBoxBackups`, `FleetBoxBackupWorker`, the broker and the key loader in `crates/fleet-server/src/box_backup.rs`. Not wired on the fleetd or CLI side. The tests that need Postgres did not run in the sandbox. Amends 0013 (the sealed store gains a backup table and key), 0087 (route B invariants 3 and 4) and 0090 (credentials and the server). Builds on 0040, 0091, 0105 and 0116.

## Context

A Managed Box keeps the User's Claude logins on its home volume `home-<box id>` (ADR-0091). The login lives nowhere else, so a lost volume, a deleted box or a failed roll (ADR-0130) costs the User every sign-in, and each one is a browser round trip through `fleet box setup`.

On 2026-11-27 the maintainer decided that the server holds an encrypted backup of the login files and can restore it into a new box. The server holds the decrypt key. The maintainer accepted that this ends the route B promise that fleet never stores Claude tokens server-side (ADR-0087). Fleet is closed pre-alpha, so the accepted risk covers no real user. The trigger for written approval from Anthropic stays as ADR-0087 states it.

## Decision

- **Scope.** The backup holds the files of the User's Claude logins: `~/.claude-logins/<name>/` and the `.claude*` files in the box home. It holds nothing else from the home volume. Slice 1 is scope A, login files only.
- **Operations.** Backup and restore are manual in slice 1. A backup is taken from a running box and restored into a new box of the same User. Restore on create is wanted and deferred.
- **Retention.** Deleting a box keeps its backups. `PurgeBoxBackups` removes every backup of one box, for a box in any state, and is scoped to its owner. The server keeps the newest 3 backups per box and prunes older ones in the transaction that inserts a new one.
- **Key.** cert-manager generates an ECDSA P-256 key into Secret `fleet-backup` (`infra/backup-issuer.yaml`, `infra/backup-certificate.yaml`). The Deployment mounts it read-only at `/etc/fleet/backup-key` and sets `FLEET_BACKUP_KEY_DIR`. The mount is optional, so the pod starts without it and backup stays off. The key is separate from the master key of ADR-0040, so a master key rotation does not touch backups.
- **Storage.** Postgres holds the encrypted backup in table `box_backup(id, owner, box_id, created_at, size, blob)` (migration `0083`). `blob` is `bytea` and `size` is its length, checked equal and capped at 32 MiB (33554432 bytes). `owner` references `users` with `ON DELETE CASCADE`. It is not a `credentials` row: it has no `kind`, no per-Job read and no `credential_use` audit row per Job. The server writes no separate audit row per backup, restore or purge.
- **Cipher.** CMS EnvelopedData through the `openssl` crate: `CmsContentInfo::encrypt` to the key's certificate with AES-256-GCM and `CMSOptions::BINARY`, stored as DER. The recipient key agreement is ECDH on P-256. `decrypt` takes the private key and the certificate. GCM authenticates the content, so one flipped byte fails the open. The loader refuses a key that is not P-256 and a certificate that does not match the key. Sealing and opening run on a blocking thread.
- **Contract.** `FleetBoxBackups` (client, per-user token): `StartBoxBackup`, `ListBoxBackups`, `RestoreBoxBackup`, `PurgeBoxBackups`. `FleetBoxBackupWorker` (per-Box token, ADR-0016 pull only): `PollBoxBackupTask`, `UploadBoxBackup` (client stream), `DownloadBoxBackup` (server stream), `ReportBoxBackupResult`. The server never dials fleetd. A client RPC queues one task per box in an in-memory broker and waits up to 120 seconds. fleetd polls about every 5 seconds, then uploads the archive or downloads the plaintext and reports the outcome. A task that fleetd was offered and has not started is offered again on the next poll, and an upload that breaks off returns the task to offered. A pending task is lost on a server restart. A result is stored only after the task is taken out of the broker while its client still waits, so a task past its wait stores nothing and prunes nothing. Purge is refused while the box has a task. `RestoreBoxBackup` with no `backup_id` restores the newest backup of the caller across all their boxes, because box names are never reused.
- **Restore scope.** 2026-11-27: any backup of a User restores into any box of that User. A restore into a new box needs the backup of the old box. The reply names the box the backup came from, so a wrong pick shows. Backups of other Users stay `NOT_FOUND`.
- **Caps.** The archive is capped at 31 MiB counted on the bytes received, never on a client claim, so the ciphertext stays under 32 MiB. Chunks are 256 KiB and the worker service decodes a message of at most one chunk plus 1 KiB. A chunk after the first must carry bytes. The upload loop has a receive deadline equal to the task wait. The server holds at most 8 tasks across all boxes and refuses more with `RESOURCE_EXHAUSTED`. Past the cap the client gets `RESOURCE_EXHAUSTED` and nothing is stored.
- **Guards.** Backup and restore need the box in state `ready` with no queued or running Job and no open shell (`ROLL_BLOCKED`, ADR-0130). The check runs at start, at restore, when an upload completes and when a download begins. A Job claimed between those checks is not blocked. Another User's box answers `NOT_FOUND` on every query, which are all scoped by owner. Errors are fixed strings that echo no box name, archive byte or path. With `FLEET_BACKUP_KEY_DIR` unset every RPC answers `FAILED_PRECONDITION`. A directory whose key pair does not load refuses server start.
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
