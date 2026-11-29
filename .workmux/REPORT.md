# Report: perf/ci-image-build

Status: first milestone. Per-step timings are not available from the repo, so the time split is unmeasured.

## Where the time goes

| Question | Finding |
|---|---|
| `needs:` between `build-box`, `build-server`, `build-ui` | None. They are parallel by design. Only `publish-server` needs `build-server` and `publish-ui` needs `build-ui`. |
| One job or several | Three build jobs, all `runs-on: docker`. No `concurrency:` key, no matrix limit. |
| Why one runner | Not in the repo. Candidates: runner `capacity` above 1, or one warm pod taking every queued job before KEDA scales out. Needs the cluster config. |
| Per-step timings (run 298, task 282) | Not read. Needs `fj -H git.simonmalm.com actions logs -r simon/fleet --job <id>` for each job. |
| Work every job repeats | `apt-get install docker.io`, a pull of the builder image, a cold `/src/target` cache mount (lost with an ephemeral runner), and a cold crates compile. |
| Work `build-box` repeats | `cargo zigbuild -p fleetd` from scratch, then downloads of Docker, claude, rustup with the 1.99 toolchain, nextest and mise, then the image push. |

## Changes (commit on this branch)

| Change | Expected saving | Status |
|---|---|---|
| `build-image.sh` push build uses `--cache-from fleet-box:buildcache` with `BUILDKIT_INLINE_CACHE=1`, then pushes the `buildcache` tag. Every download layer sits above `COPY fleetd`, so a release with unchanged pins reuses them. | The Docker, claude, rustup and toolchain, nextest and mise downloads. Likely 2 to 5 minutes. | Unverified until a real run. The first run after merge has no cache tag and builds in full. |
| `build-image.sh` prints seconds elapsed after fleetd build, image build, image push and cache push. | None. Makes the next run's split readable. | Tested with a stub. |
| `deploy/sandbox/test-build-image.sh`, wired into `ci.yml`. Checks the cache flags, the digest ref file and that a non-push build uses no cache. | None. | Passes. |

Cache correctness: the cache matches on instruction text, build args and parent layer. A changed version, checksum or base digest rebuilds from that layer down. The pin flow is untouched: the digest still comes from the release tag's `docker push`, so `pin-image.sh`, `check-kinds.sh` and the `box image:` line are unchanged.

Not done, with reason:
- Downloads into `base.Dockerfile`: needs a base build and a new `ARG BASE_IMAGE` pin before the commit works. The inline cache gets the same saving with no pin.
- Cargo caching: cache mounts and intermediate stages stay out of an inline cache, and ADR-0114 rejected `--cache-to` (needs a `docker-container` builder). The fleetd and fleet-server builds each compile shared dependencies cold. Merging them into one cargo invocation is the next largest win but restructures three Dockerfiles and the workflow, and I could not test it here. Decide after reading the logs.
- `--no-install-recommends` on the `docker.io` install: untested against the runner, a few seconds per job.

## Unverified until a CI run

- The `buildcache` tag is read and written with the runner's Docker (default driver). Inline cache works there; a missing tag on the first run should only warn.
- Whether Harbor keeps the tag (retention policy).
- The saving figures above.

## Runner proposals (no repo change)

1. Check `capacity` in the runner config. With `capacity: 1` per pod and KEDA `metrics-api`, one pod takes one job.
2. Check the KEDA trigger target and `pollingInterval`. A warm pod that grabs every job before the scaler reacts explains the single runner. Lowering the metric target value to 1 job per pod makes it scale per queued job.
3. Raise `maxReplicaCount` only if the logs show jobs queued while pods were below max.
4. Use a runner job image with docker preinstalled to drop the `tooling` step from all five jobs.
5. Persist a BuildKit state or `/src/target` volume on a runner, or move to a `docker-container` builder, to cache cargo.

## Requests to the coordinator

Logs of run 298 for the `build-box`, `build-server`, `build-ui` jobs, plus the ScaledJob and runner config.
