# Report: perf/ci-image-build

Status: final. `mise run verify` passed.

## Where the time went

Run 298 (from `.workmux/log-659.txt`, `log-660.txt`, `log-661.txt`, first and last line only):

| Job | Runner | Start | Duration |
|---|---|---|---|
| build-box | 2b75c69a | 19:51:43 | 23m06s |
| build-server | 3d063a0c | 19:51:43 | 20m58s |
| build-ui | 84bd06d1 | 19:51:43 | 22m47s |

- The three builds ran in parallel on three runners. My earlier single-runner reading was wrong. There is no `needs:` between them, and KEDA scaled out correctly.
- Each job is slow on its own. `build-ui` takes 22m47s although it runs no cargo and builds in about 9 s locally with the baked UI builder (ADR-0114). So the time is mostly work every job shares, not cargo: the `apt-get install docker.io` tooling step, the pull of the builder image, the checkout, and the push, run through a DinD sidecar.
- The runner container in `scaledjob.yaml` has a 1 CPU limit and 2Gi memory. The Docker daemon sidecar (`DOCKER_HOST=tcp://localhost:2376`) is not in the extract I have, so its limits are unknown. Three pods on one node may contend for CPU and disk. Not confirmed.
- Per-step timings are still unmeasured. The logs hold only the first and last line. The next run's `build-image.sh` phase prints split the box job into fleetd build, image build, push and cache push. The server and UI jobs have no such prints, and Forgejo's per-step times for them (`fj -H git.simonmalm.com actions logs -r simon/fleet --job <id>`) are the missing data.

Correction to my estimate below: the cache saving was sized on the box job's downloads alone. Since the UI job is as slow with none of them, that saving cannot account for most of the 23 minutes.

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

1. Use a runner job image with docker preinstalled to drop the `tooling` step from all five jobs. Proposal 1 of the first report is dropped with the scaling ones (capacity, KEDA target, max replicas): the scaling works.
2. Persist a BuildKit state or `/src/target` volume on a runner, or move to a `docker-container` builder, to cache cargo.
3. Read the Docker sidecar's CPU and memory limits and the node's load when three builds start together. If the sidecar shares one CPU, raising it is the likeliest single fix. Unconfirmed.

## Requests to the coordinator

Forgejo per-step times for run 298 (the three jobs), and the DinD sidecar spec from the ScaledJob.
