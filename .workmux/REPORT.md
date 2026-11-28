# Report: setup sign-in UX

Status: done. fleet-cli tests pass (880 passed, 292 DATABASE_URL tests filtered); fmt and clippy clean.

## Root cause
1. Second link: `signin_link::render` printed a hyperlink row and then the plain URL again, after claude's own URL. Fix: render only the hyperlink row.
2. Stuck shell: the typed command ended after `find ... chmod`, so the interactive shell stayed open. Fix: keep the login status in `s`, run the chmod, then `[ "$s" -eq 0 ] && exit`. A failed login leaves the shell open.

## Changed files
- crates/fleet-cli/src/signin_link.rs, exec.rs (render and its tests)
- crates/fleet-cli/src/setup.rs (command, doc, tests: real `sh` with fake claude, exit 0 closes, exit 1 stays)
- docs/adr/0087-...md, docs/decisions.md

## Not verified
A live box sign-in with the real `claude auth login`. DATABASE_URL tests.
