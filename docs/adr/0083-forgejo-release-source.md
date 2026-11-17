# Forgejo is the release source

Status: Accepted 2026-11-16. Feed host built and wired (rf2: the server's `FLEET_UPDATE_HOST` feed). The fleetd `update_hosts` rule and `install.sh --update-host` are superseded by ADR-0085, built and wired: fleetd ignores the key and the install script ignores the flag. Manifest signing built (rf3: the Forgejo workflow signs and publishes the manifest). Infra env built (rf4: `infra/deployment.yaml` sets `FLEET_UPDATE_HOST` to `git.simonmalm.com` and `FLEET_UPDATE_REPO` to `simon/fleet-releases`). fleetd refuses a manifest whose version is not newer than the running one, whatever its `seq` (rf5). Supersedes in part ADR-0060 (feed URL and host) and ADR-0061 (first-hop host and redirect hosts). Amends ADR-0017 and ADR-0047 (release source). The trust model of ADR-0047 and ADR-0050 is unchanged.

The user decided on 2026-11-16 that releases and deploys go to Forgejo only, with no GitHub push mirror. A GitHub test repository stays, as a Job target only.

Before rf2 the code fetched from GitHub. `ReleaseFeed` in `crates/fleet-server/src/update_feed.rs` built `https://github.com/{owner}/{repo}/releases/latest/download/manifest.json` and the same path with `.minisig`. `ReleaseFetcher` took `github.com` as the first-hop host and the redirect hosts from `UPDATE_REDIRECT_HOSTS` in `crates/fleet-proto/src/lib.rs`. fleetd's default `update_hosts` reused that list. The Forgejo `release.yml` published archives to a separate `<repo>-releases` repository with no manifest, and `.github/scripts/build_release_manifest.sh` wrote `github.com` asset URLs. rf2, rf3 and rf4 replaced each of these.

## Decision

### Source and config

- The release source is a Forgejo instance. Built and wired in code (rf2). Infra env built (rf4).
- `FLEET_UPDATE_REPO` names the releases repository as `owner/repo`, the `<repo>-releases` repository the Forgejo workflow publishes to. The owner follows the Forgejo user name rules: 1 to 40 bytes of letters, digits, `.`, `_` and `-`, starting with a letter or digit, ending with neither separator, and with no two separators in a row. The repository is 1 to 100 bytes of letters, digits, `.`, `_` and `-`, and not `.`, `..` or `-`. Built and wired (rf2, `UpdateRepo::parse` in `crates/fleet-server/src/config.rs`).
- A new server variable, `FLEET_UPDATE_HOST`, names the Forgejo host. It is an exact lowercase DNS name with no port, no userinfo and no trailing dot, validated at startup like the other feed settings: anything else, `host:port` included, stops startup. The feed therefore always uses port 443. Built and wired (rf2).

### Feed URL

The server fetches:

- `https://{host}/{owner}/{repo}/releases/download/latest/manifest.json`
- `https://{host}/{owner}/{repo}/releases/download/latest/manifest.json.minisig`

Forgejo has no `/releases/latest/download/` route. Its download route takes the tag as a path segment ([source code: routers/web/web.go](https://codeberg.org/forgejo/forgejo/src/branch/forgejo/routers/web/web.go)):

> m.Get("/releases/download/{vTag}/{fileName}", repo.MustBeNotEmpty, repo.RedirectDownload)

`RedirectDownload` treats the tag `latest` as the latest release only when no tag of that name exists ([source code: routers/web/repo/repo.go](https://codeberg.org/forgejo/forgejo/src/branch/forgejo/routers/web/repo/repo.go)):

```go
} else if len(releases) == 0 && vTag == "latest" {
    release, err := repo_model.GetLatestReleaseByRepoID(ctx, ctx.Repo.Repository.ID)
```

- Caveat: a release tagged literally `latest` shadows the fallback, and the feed then serves that release. The releases repository must never carry a tag named `latest`.
- Latest is the newest non-draft, non-prerelease release by creation time. Forgejo ignores the version when it picks it ([source code: models/repo/release.go](https://codeberg.org/forgejo/forgejo/src/branch/forgejo/models/repo/release.go)):

  > And(builder.Eq{"is_draft": false}).
  > And(builder.Eq{"is_prerelease": false}).

  > Desc("created_unix", "id").

  A patch release published for an older line after a newer release becomes latest. Its `seq` is the later signing time, so the `seq` gates of the server and fleetd pass it. The version gate refuses it on every Box that runs a newer version (see Manifest), so that Box stays on its version. A Box that runs an older version takes it.

### Redirect allowlist

- The first-hop host and the only redirect host are the configured `FLEET_UPDATE_HOST`. The GitHub hosts leave the server's list. Built and wired (rf2).
- Forgejo serves attachments from local storage with a 200. It redirects only when the attachment has an `ExternalURL`, or when MinIO storage runs with `SERVE_DIRECT` ([source code: routers/web/repo/attachment.go](https://codeberg.org/forgejo/forgejo/src/branch/forgejo/routers/web/repo/attachment.go)):

  ```go
  if setting.Attachment.Storage.MinioConfig.ServeDirect {
      u, err := storage.Attachments.URL(attach.RelativePath(), attach.Name, nil)
      if u != nil && err == nil {
          ctx.Redirect(u.String())
  ```

- Operator requirement: `SERVE_DIRECT` stays off for the attachment storage of the releases host. An operator who turns it on adds the storage host to the allowlist, or every fetch ends in a host refusal.
- The hop bound, the `Location` cap and the parsing rules of ADR-0061 are unchanged.
- History, superseded by ADR-0085 (built and wired): fleetd now takes the download host from the signed manifest and ignores `update_hosts`. Before that, fleetd downloaded archives from the asset URLs in the manifest, so its `update_hosts` had to name the Forgejo host. Built and wired (rf2): `update_hosts` has no default, self-update stays off while it is unset or empty, an entry outside the host grammar (a wildcard included) stops fleetd startup, and the install script writes it from `--update-host`. A Box on fleetd 0.4.x downloads only from the hosts in its own config, so an operator sets `update_hosts` to the Forgejo host on every Box before the v0.5.1 tag (deploy/README.md, Forgejo release cutover).

### Manifest

- The manifest asset URLs point at the Forgejo releases repository. `build_release_manifest.sh` takes the host and repository as inputs instead of hardcoding `github.com`. Built (rf3).
- The Forgejo workflow takes the manifest host from the `RELEASES_HOST` Actions variable, default `git.simonmalm.com`, never from `github.server_url`: forgejo-runner sets `server_url` to the address the runner registered with, which on the v0.5.1 run was not https. `.github/scripts/release_base_url.py` refuses anything other than a bare lowercase DNS name before the build starts. The publish API calls stay on `github.server_url`. Built and wired (rfx).
- `seq` stays above the last `seq` published on GitHub, so a Box that took a GitHub manifest accepts the first Forgejo one.
- The minisign signing key is a Forgejo Actions secret. Which key goes there, the existing release key or a new one with a trust root rotation per ADR-0050, is a pending human decision. Built (rf3): the Forgejo workflow signs with the `FLEET_UPDATE_SIGNING_KEY` secret and verifies the result against the embedded trust root before it publishes.
- fleetd verifies every manifest against `/etc/fleetd/update.pub` or the embedded key, as today.
- The Forgejo workflow sets `seq` to the UTC epoch seconds at signing (rf3). An older tag signed later carries the highest `seq` and passes the `seq` gate. The version gate of ADR-0047 closes that rollback: after the signature check and before any download, fleetd parses the manifest version and refuses the manifest unless the version is strictly greater by semver than the running version, which comes from the build (`CARGO_PKG_VERSION`). A higher `seq` does not lift the refusal. A version that fails to parse is refused. fleetd refuses with `UpdateError::VersionNotNewer`, whose text is `manifest version is not newer than the running one`, and logs `update offer ignored` at info with the fixed reason `version not newer` (`crates/fleetd/src/update.rs`, `crates/fleetd/src/update/driver.rs`). Neither line carries the offered version string. Built and wired (rf5).
- v0.5.0 stays without a manifest. The first Forgejo release with a manifest is v0.5.1.

### Unverified

- Unverified: the quoted lines come from the Forgejo `forgejo` development branch, fetched 2026-11-16. The v11 and v12 release branches were not checked line by line, and the version that added the `latest` fallback in `RedirectDownload` was not found.
- Unverified: the redirect status code `ctx.Redirect` sends. The fetcher follows any 3xx it accepts, so the code does not change the design.
- Unverified: whether the automatic Actions token uploads release assets without extra config.
- Unverified: the quotes came through a fetch tool that summarised pages, and line numbers were not recorded.

## Consequences

- The server's egress for the feed is one host, the Forgejo host, instead of three GitHub hosts.
- A Forgejo outage delays new releases and leaves Boxes on the last good pair, as a GitHub outage did.
- A deploy that sets `FLEET_UPDATE_REPO` without `FLEET_UPDATE_HOST` needs a defined behaviour. rf2 makes the pair both-or-neither and refuses startup on one alone. Built and wired.
- Laptops and Template builds that install through the mise `github:` backend (ADR-0017) need a new install source. This ADR does not pick one. Boxes install through `deploy/box/install.sh` from the Forgejo releases repository.
- Until the first signed Forgejo release exists, every server poll fails and logs `release feed fetch failed` at warn. The wait between polls doubles up to one hour while that lasts.

## Alternatives considered

- **A GitHub push mirror.** The user rejected it on 2026-11-16: one release source, no second copy to keep in sync.
- **Keep the GitHub URL shape on Forgejo.** Forgejo has no `/releases/latest/download/` route, so the path must change.
- **A tagged release named `latest` overwritten on each release.** It removes the dependency on Forgejo's fallback, but moves a tag on every release and breaks the creation-time ordering the fallback gives. Inferred, not part of the design.
