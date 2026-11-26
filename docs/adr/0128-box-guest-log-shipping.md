# Box guest log shipping to the server

Status: Proposed 2026-11-26. Built in the server and CLI: `ReportBoxLog`, `GetBoxLogs`, the `failure_log` field of `ReportJobRequest`, migration `0079_box_log.sql`, the retention sweep and `fleet box logs`. Built in the box image: the boot log is group-readable by `fleet-log`. Built in fleetd (`crates/fleetd/src/box_log`): the journal reader, the ring, the sender that calls `ReportBoxLog` and the failure tail on the terminal `FAILED` report, wired in `run_with_shell` for managed and own boxes. Not run on a live box. The server tests need Postgres and were not run in the job box. Amends ADR-0055 and ADR-0087.

## Context

The guest journal of a managed box (a Kata microVM, ADR-0087) never reaches the owner. `kubectl logs` is empty, `kubectl exec` fails with `Device or resource busy`, the box user cannot read the journal, and `box-bootlog.sh` wrote `/home/box/.fleet-boot.log` as root with mode 0600. The journald console forward of 2026-11-22 did not change that. A job failed with "workspace could not be prepared" and no line explaining the cause survived.

## Decision

- **fleetd ships a bounded, redacted journal tail to the server.** It uses the box token channel that `ReportBoxFacts` and `ReportLogin` already use. No homelab or egress change is needed.
- **`ReportBoxLog`** takes a per-Box token (`Requirement::Box`). It carries a unit and lines, and names no box: the box and its owner come from the token. The server refuses the write unless the token user owns a live managed box or an enrolled own box of that name, with the same check as `ReportBoxFacts`. A token user's report for another user's box answers `PERMISSION_DENIED` with one fixed text.
- **Unit and level are enums.** Units: `FLEETD`, `JOB`, `ENROL`, `DOCKERD`, `BOOT`. Levels: `ERROR`, `WARN`, `INFO`, `DEBUG`. `UNSPECIFIED` and any unknown number are refused.
- **Limits, in `fleet_core::box_log`.** At most 500 lines and `MAX_BOX_LOG_REPORT_BYTES` (64 KiB) of text per report, at most 2048 bytes per line, at most 100 lines in a job tail. fleetd cuts to the same constants, so a conforming box never trips them. The server validates once, in the handler, and refuses a violation with one fixed message that names no field and echoes no line.
- **The server cleans and redacts every line.** It replaces each control character, tab included, with a space, then redacts with the `fleet-core` redactor (the work redactor: the box token, the client token, GitHub installation tokens by shape and box tokens by shape), then cuts to the line limit. It redacts before it cuts, so a secret that a cut would split is masked first. Redaction is exact-match and best effort, like every use of that redactor.
- **Storage.** `box_log` holds one row per line: owner, box name, optional job id, unit, level, text, byte count and the server receive time. The box clock is not trusted or stored. A write trims the box to its byte budget in the same transaction.
- **Retention.** Unattached lines live 7 days or 5 MiB per box, whichever limit trips first. The hourly retention loop prunes by age and by size. Rows with a job id are exempt and are deleted with the job row (`ON DELETE CASCADE`).
- **Failure tail.** `ReportJobRequest.failure_log` carries the last lines of the unit that failed the job. The server stores them with the job id and replaces an earlier tail of the same job. A tail outside the limits is dropped with a fixed warning and the job report still lands: display data does not block a failure report. Only a per-Box token stores a tail.
- **`GetBoxLogs`** takes a per-user token. A user reads a box they own. An admin reads any box when the request names it. An empty name means the caller's only box with logs: two or more return `INVALID_ARGUMENT`, none returns `NOT_FOUND`. A box of another user and an unknown box both return `NOT_FOUND` with the same text. Filters: `job_id` returns only the tail attached to that job, `unit`, `since_seconds` (relative to the server clock) and `limit` (default 200, at most 1000, newest lines when more match). The reply lists lines oldest first. A session may call it as a read.
- **CLI.** `fleet box logs [<name>] [--job ID] [--since DUR] [--unit U]` prints time, unit, level and text per line. `DUR` is a number with `s`, `m`, `h` or `d`.
- **Log text is display only.** It never grants permission and no code path reads it to decide anything (ADR-0101).
- **fleetd shipper.** fleetd follows the journal through one fixed `journalctl` argv (`--follow --output=json --all`, a field list and one `-u` per unit pattern), with no job-controlled argument. The only value from the journal that reaches an argv is the resume cursor, and only when it matches `[A-Za-z0-9=;_-]` up to 512 bytes. The reader starts before enrolment and keeps lines in a 256 KiB ring that drops its oldest line when full. The sender starts after enrolment and sends one `ReportBoxLog` per unit every 5 seconds on the box token, at most 8 per tick, with a 10 second timeout. A failed send puts the batch back, and the next wait is the longer of 5 seconds and a jittered backoff that only a successful send resets. A refused batch (`INVALID_ARGUMENT`, `PERMISSION_DENIED`) is dropped. The unit map is `fleetd.service` to `FLEETD`; `fleet-agent@`, `fleet-env@` and `fleet-tool-install@` to `JOB`; `box-enroll.service` to `ENROL`; `dockerd.service` and `docker.service` to `DOCKERD`; `box-bootlog.service` and `docker-data.service` to `BOOT`. A line from pid 1 about a unit (`_SYSTEMD_UNIT=init.scope`) maps through its `UNIT` field. Priority 0 to 3 is `ERROR`, 4 `WARN`, 7 `DEBUG`, anything else `INFO`. fleetd needs the `systemd-journal` group to read other units: `SupplementaryGroups=systemd-journal` in both fleetd unit files. That group reads the whole journal, not only the mapped units. The reader skips an entry over 64 KiB and decodes a binary message lossily.
- **fleetd failure tail.** The runner keeps the last 100 lines per job unit (16 jobs) and the last 100 lines of `fleetd.service`. A terminal `FAILED` report carries the job unit tail, else the `fleetd.service` tail, cut to 100 lines and 64 KiB and redacted again with the job's redactor. A job that fails before its unit starts, such as "workspace could not be prepared", therefore carries the daemon lines around the failure, which include the warning with the clone detail. fleetd adds no line of its own and puts no prompt text in one.
- **Boot log readable by the box user.** `box-bootlog.sh` writes the log with `umask 027`, mode 0640 and group `fleet-log`. `sysusers.d` creates the group and the image adds the box user to it. The Job account and `fleetd` are not members: neither needs to read the boot log, and a compromised Job gains nothing from it.

## Alternatives rejected

- **A forwarder to Alloy or Loki.** The box egress floor (ADR-0087) allows the server and little else. A log forwarder needs a second destination, so it opens the floor for every box.
- **The boot log only.** It covers the first minutes and nothing about a job that fails an hour later. The failing line in the incident came after boot.
- **Console to pod stdout.** The journald console forward is in the image, and `kubectl logs` stays empty under Kata. Unverified: why. The cause may be the console device, the shim or the log path.
- **A client-named box id on the report.** The token already names the box. A second name is a second way to be wrong and a way to write into another box.

## Not built

- A persistent journal cursor: a fleetd restart re-reads the last 200 lines of the mapped units and ships them again.
- Level from the message text: `fleetd` logs to stderr, so its lines carry journal priority 6 and show as `INFO`.
- A final flush at shutdown: lines still in the ring when fleetd stops are lost.
- Shipping from a static box (`FLEET_TOKEN`, no enrolment).
- A web page for the logs.
- A per-box report rate limit. The byte budget bounds storage, and a box can still write the budget repeatedly inside the sweep period.

## Consequences

- Inferred, not part of the design: a box that reports a line the redactor cannot match (an encoded or split secret) stores it. The redactor does not catch base64, URL-encoded or split forms.
- Inferred, not part of the design: the size trim runs on every write and sums the unattached rows of one box, so a box at its budget pays one windowed delete per report.
- Unverified: the migration, the store queries and the server tests ran only through `cargo check` and clippy in the job box, which has no Postgres.
- Unverified: the shipper ran only against a fake journal source and a fake sink. Not run against a real `journalctl`, a real `systemd-journal` group or the server.
- Unverified: group membership of the box user after `useradd --groups fleet-login,fleet-log` on a real image build.
