# Job unit procfs visibility

Status: Accepted 2026-11-22, built and wired (`fleet-agent@.service` and the install smoke command); unit directives not run on a live host. Amends ADR-0031.

## Context

`fleet-agent@.service` set `ProcSubset=pid`, which removes every non-pid procfs entry. A job could not read `/proc/meminfo`, which tools use to size themselves. Binding `/proc/meminfo` beside `ProcSubset=pid` could not be probed without root.

## Decision

The job unit drops `ProcSubset=pid` and keeps `ProtectProc=invisible`. Other users' pids stay hidden. `fleet-env@.service` and `fleet-tool-install@.service` keep `ProcSubset=pid`, because jobs do not run in them. The install smoke command in `deploy/box/install.sh` runs without `ProcSubset=pid` and reads `/proc/meminfo` as `fleet-job`.

## Consequences

- `/proc/meminfo` shows the VM memory, not `MemoryMax=2300M`.
- A job reads the guest kernel's other procfs files, such as `/proc/sys` and `/proc/cpuinfo`, read-only.
- The job has an empty capability set and `NoNewPrivileges=yes`, so it cannot write them.
- Pinned by `agent_unit_leaves_proc_meminfo_readable_and_other_pids_hidden`.
