# Ask images

Status: Proposed 2026-11-22, contract and stubs built in Wave 0, no runtime path calls it yet. Images are refused until Wave 2 (`IMAGES_ENABLED` is false). Builds on ADR-0035, ADR-0063 and ADR-0072.

## Context

A decision option or a plan step can carry an image the designer agent made, so the owner compares A and B on a phone. Images are job-supplied bytes, so each one is hostile input.

## Decision

- **Types.** PNG, JPEG and WebP. No SVG, GIF or PDF. A magic-byte sniff in `fleet_core::image_meta` decides the type. The client mime claim is ignored.
- **Limits.** 2 MiB each, 6 per version, 8 MiB per version, 4096 pixels per side, 16 megapixels, 200 MiB per user. Dimensions come from headers. Upload chunks are 256 KiB or less.
- **No decode.** The server never decodes, so it has no decompression-bomb surface. The pixel cap protects the phone. EXIF is not stripped and no re-encode runs.
- **Reference.** `image: {hash, alt}`. `alt` is required and passes the hostile-text filter. The hash is the sha256 of the bytes.
- **Storage.** Postgres `bytea`, content-addressed per user, insert-only, as profile blobs (ADR-0035). Kept 14 days after the Ask is terminal. Staged uploads never referenced are swept after 1 hour.
- **Upload path.** The helper in the Job reads the file and streams chunks over the Job socket. fleetd never opens a job-supplied path. fleetd validates, then forwards with `PutAskImage`.
- **Fetch.** The phone loads a same-origin route from the Node UI. Node calls `GetAskImage` with the session and sets headers from the validated mime enum: `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox`, `Cache-Control: private, max-age=3600`. No signed URLs. `img-src 'self'` already covers it (ADR-0072).
- **Access check.** The hash must belong to that version's referenced set and `ask.user_id` must equal the caller. A hash alone grants nothing.
- **Wave 0.** `PutAskImage` and `GetAskImage` exist in the proto and answer `FAILED_PRECONDITION` (`ERR_ASK_IMAGES_DISABLED`). A spec that names an image is refused while `IMAGES_ENABLED` is false.

## Alternatives rejected

- Object storage. It adds a service for a few megabytes per user.
- Signed URLs. They leak and need an expiry path.
- Server re-encode. It adds a decoder to the trust boundary.

## Consequences

- Inferred, not part of the design: EXIF location data in a designer image reaches the owner's phone only, since the same-origin fetch is session bound.

## Unverified

- The JPEG header scan against truncated and crafted files beyond the unit tests.
