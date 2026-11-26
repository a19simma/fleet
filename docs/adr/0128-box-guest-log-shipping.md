# Box guest log shipping to the server

Status: Proposed 2026-11-26. Built in the server and CLI: `ReportBoxLog`, `GetBoxLogs`, the `failure_log` field of `ReportJobRequest`, migration `0079_box_log.sql`, the retention sweep and `fleet box logs`. Built in the box image: the boot log is group-readable by `fleet-log`. Not built: the fleetd shipper that calls `ReportBoxLog` and the fleetd side of the failure tail. The server tests need Postgres and were not run in the job box. Amends ADR-0055 and ADR-0087.

## Context

The guest journal of a managed box (a Kata microVM, ADR-0087) never reaches the owner. `kubectl logs` is empty, `kubectl exec` fails with `Device or resource busy`, the box user cannot read the journal, and `box-bootlog.sh` wrote `/home/box/.fleet-boot.log` as root with mode 0600. The journald console forward of 2026-11-22 did not change that. A job failed with "workspace could not be prepared" and no line explaining the cause survived.

## Decision

- **fleetd ships a bounded, redacted journal tail to the server.** It uses the box token channel that `ReportBoxFacts` and `ReportLogin` already use. No homelab or egress change is needed.
- **`ReportBoxLog`** takes a per-Box token (`Requirement::Box`). It carries a unit and lines, and names no box: the box and its owner come from the token. The server refuses the write unless the token user owns a live managed box or an enrolled own box of that name, with the same check as `ReportBoxFacts`. A token user's report for another user's box answers `PERMISSION_DENIED` with one fixed text.
- **Unit and level are enums.** Units: `FLEETD`, `JOB`, `ENROL`, `DOCKERD`, `BOOT`. Levels: `ERROR`, `WARN`, `INFO`, `DEBUG`. `UNSPECIFIED` and any unknown number are refused.
- **Limits, in `fleet_core::box_log`.** At most 500 lines and `MAX_BOX_LOG_REPORT_BYTES` (64 KiB) of text per report, at most 2048 bytes per line, at most 100 lines in a job tail. fleetd cuts to the same constants, so a conforming box never trips them. The server validates once, in the handler, and refuses a violation with one fixed message that names no field and echoes no line.
- **The server cleans and redacts every line.** It replaces each control character, tab included, with a space, then redacts with the `fleet-core` redactor (the work redactor: the box token, the client token, GitHub installation tokens by shape and box tokens by shape), then cuts to the line limit. It redacts before it cuts, so a secret that a cut would split is masked first. The redactor holds the exact box token and client token, and masks by shape the GitHub installation token, the box token, a per-user API token (`flt_` and 64 hex digits), `sk-ant-` keys, GitHub `ghp_`, `gho_`, `ghu_`, `ghr_` and `github_pat_` tokens, JSON web tokens and the value after `Bearer ` (`with_common_shapes`). It works line by line: a secret split over two lines or two reports, an encoded form and a secret without a known shape reach storage.
- **Storage.** `box_log` holds one row per line: owner, box name, optional job id, unit, level, text, byte count and the server receive time. The box clock is not trusted or stored. Every line is charged at least 64 bytes against the budget (`BOX_LOG_ROW_FLOOR_BYTES`), and an empty line is refused, so short lines cannot hold millions of rows. A write trims the box to its byte budget and to 20 000 rows in the same transaction, after it locks the box row `FOR SHARE`.
- **Retention.** Unattached lines live 7 days or 5 MiB per box, whichever limit trips first. The hourly retention loop prunes by age, by size and by row count. Rows with a job id are exempt and are deleted with the job row (`ON DELETE CASCADE`).
- **Failure tail.** `ReportJobRequest.failure_log` carries the last lines of the unit that failed the job. The server stores them with the job id and replaces an earlier tail of the same job. A tail outside the limits is dropped with a fixed warning and the job report still lands: display data does not block a failure report. Only a per-Box token stores a tail, and only on a report whose terminal state is `FAILED`. Each user keeps at most 5 MiB and 20 000 rows of tails under the same 64-byte row floor: a new tail evicts the oldest tail rows of that user past the budget.
- **`GetBoxLogs`** takes a per-user token. A user reads a box they own. An admin reads any box when the request names it. An empty name means the caller's only box with logs: two or more return `INVALID_ARGUMENT`, none returns `NOT_FOUND`. A box of another user and an unknown box both return `NOT_FOUND` with the same text. Filters: `job_id` returns only the tail attached to that job, `unit`, `since_seconds` (relative to the server clock) and `limit` (default 200, at most 1000, newest lines when more match). The reply lists lines oldest first. A session may call it as a read.
- **CLI.** `fleet box logs [<name>] [--job ID] [--since DUR] [--unit U]` prints time, unit, level and text per line. `DUR` is a number with `s`, `m`, `h` or `d`.
- **Log text is display only.** It never grants permission and no code path reads it to decide anything (ADR-0101).
- **Boot log readable by the box user.** `box-bootlog.sh` writes `/var/log/fleet/boot.log` in a root-owned directory (`root:fleet-log`, 0750) that the box user cannot write, with mode 0640 and group `fleet-log`. A script running as root on a path inside a box-writable directory followed a planted symlink (SEC-002), so the log moved out of `/home/box`; the script also removes a symlink at the log and tmp paths and writes with `install` and `chgrp -h`. The log lives on the container filesystem and does not survive a pod restart; the home volume copy did. The boot log is not redacted: it holds unit status, environment variable names and file sizes, never values, and the box user, who is group-readable, can read all of it (SEC-004). `sysusers.d` creates the group and the image adds the box user to it. The Job account and `fleetd` are not members: neither needs to read the boot log, and a compromised Job gains nothing from it.

## Alternatives rejected

- **A forwarder to Alloy or Loki.** The box egress floor (ADR-0087) allows the server and little else. A log forwarder needs a second destination, so it opens the floor for every box.
- **The boot log only.** It covers the first minutes and nothing about a job that fails an hour later. The failing line in the incident came after boot.
- **Console to pod stdout.** The journald console forward is in the image, and `kubectl logs` stays empty under Kata. Unverified: why. The cause may be the console device, the shim or the log path.
- **A client-named box id on the report.** The token already names the box. A second name is a second way to be wrong and a way to write into another box.

## Not built

- The fleetd shipper: unit selection, cursor, batching, backoff and the journal group fleetd needs to read other units.
- The fleetd attach of the failure tail to `fail_job` reports.
- A web page for the logs.
- A per-box report rate limit. The byte budget bounds storage, and a box can still write the budget repeatedly inside the sweep period.

## Consequences

- Inferred, not part of the design: a box that reports a line the redactor cannot match (an encoded secret, one split over two lines, or one with no known shape) stores it. The redactor does not catch base64, URL-encoded or split forms.
- Inferred, not part of the design: the size trim runs on every write and sums the unattached rows of one box, so a box at its budget pays one windowed delete per report.
- Unverified: the migration, the store queries and the server tests ran only through `cargo check` and clippy in the job box, which has no Postgres.
- Unverified: group membership of the box user after `useradd --groups fleet-login,fleet-log` on a real image build.
