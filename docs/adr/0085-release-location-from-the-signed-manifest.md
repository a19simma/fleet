# fleetd takes the release host from the signed manifest

Status: Accepted 2026-11-17. The server release path check is built and wired (UO-2: `ReleasePath` and `GateOutcome::ForeignUrl` in `crates/fleet-server/src/update_feed.rs`, applied by the feed poller to every pair from `ReleaseFeed`). The fleetd half is built and wired (UO-3: the stager allows only the host of the signed `Target.url` per download, and fleetd ignores `update_hosts` with a key-only warning). The release feed honours the `git_hosts` private-address grant of the update host (UO-2 follow-up, wired in `main.rs`). `install.sh --update-host` is accepted and ignored (UO-5). Supersedes in part ADR-0083 (fleetd `update_hosts` and `--update-host`). Amends ADR-0047 (staging host rule) and ADR-0061 (fleetd redirect hosts). The trust model of ADR-0047 and ADR-0050 is unchanged.

## Context

fleetd downloads the release archive from `Target.url` in the manifest the server relays in `HeartbeatReply`. Since ADR-0083 the archive host must also appear in fleetd's `update_hosts`, which has no default: an unset key turns self-update off, and every Box needs the forge host in its config. The server already knows the release source from `FLEET_UPDATE_HOST` and `FLEET_UPDATE_REPO`. The user decided on 2026-11-17 that fleetd needs no update host, neither compiled in nor in config.

The manifest is signed with the release key, and its target URLs are part of the signed bytes. The host in `Target.url` is therefore chosen by the signer, and no server or network party can change it.

## Decision

- fleetd allows exactly one host per archive download: the host of the signed `Target.url`. The first hop, every redirect hop and the final host must equal it.
- fleetd keeps every other check: the minisign signature against update.pub or the embedded key, the version, seq and protocol gates, `https` on port 443, the URL grammar (no userinfo, no backslash, no IP literal, at most `MAX_URL_BYTES`), at most `MAX_ARCHIVE_REDIRECTS` hops, the public-address check on every connected socket, the size cap and the sha256.
- `update_hosts` in the fleetd config is ignored. Any value parses. fleetd logs one warning that names the key and not the value. Other unknown keys still stop startup.
- Self-update runs whenever the heartbeat runs.
- fleet-server relays a manifest only when it has at least one target and every target URL is `https://{FLEET_UPDATE_HOST}/{owner}/{repo}/releases/download/{tag}/{asset}`, compared byte for byte, with `{tag}` and `{asset}` each of `[A-Za-z0-9._-]` and neither `.` nor `..`, at most 2048 bytes in all. No port, userinfo, query, fragment or percent-encoding passes. Otherwise the gate answers `ForeignUrl`, the server keeps the last good pair and logs the fixed warning `release feed pair rejected` with the outcome name.
- `HeartbeatReply` is unchanged. No proto field is added.
- `install.sh --update-host` is accepted and ignored for one release, then removed.

## Consequences

- A Box needs no release config. A new Box updates as soon as its heartbeat reaches the server.
- Moving the release host takes a manifest signed with new URLs and a matching `FLEET_UPDATE_HOST`. No Box config changes.
- The signer, not the Box operator, decides which public host a Box downloads from. A stolen signing key can already ship arbitrary code, so this adds no power to it.
- A compromised server can withhold updates and can relay any manifest the key ever signed; the version and seq gates refuse older ones. It cannot change the URL, the bytes or the version.
- Box egress to the release host is still required.
- A Box that rolls back to a binary before this ADR reads `update_hosts` again, so operators keep the key in existing configs.

## Alternatives considered

- An unsigned `update_archive_url` field in `HeartbeatReply` set from server config. Rejected: a compromised server could send Boxes to any public host.
- Archive download through the server over a streaming RPC. Rejected for now: a new RPC and a large stream per Box through the gRPC server, for the gain of no Box egress to the forge.
- A compiled-in default host. Rejected by the user.
- Redirects to hosts other than the signed host. Rejected: ADR-0083 already requires `SERVE_DIRECT` off, and one host keeps Box egress narrow.
- Refusing `update_hosts` again in a later release. Rejected: a pre-0085 binary reached by rollback needs the key.
