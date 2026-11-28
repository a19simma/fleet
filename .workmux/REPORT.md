# Report: keychain opt-out

## Changed
- `FLEET_NO_KEYCHAIN` and `fleet auth login --no-keychain`. Constant `config::NO_KEYCHAIN_VAR`. The variable parses strictly: `1`, `true`, `yes` (any case, trimmed) opt out; empty, `0`, `false`, `no` do not; anything else is `ConfigError::BadNoKeychain` with fixed text.
- `StoreSet::without_keychain()`: reads and saves go to the file only. Precedence under opt-out: env, then file.
- Login under the opt-out makes no keychain call and prints one fixed line (`KEYCHAIN_MAY_REMAIN`) that an earlier keychain token may outrank the new one and `fleet auth logout` without the opt-out removes it.
- Logout under the opt-out ignores keychain errors; it still revokes file tokens and deletes the file. Without the opt-out it is unchanged.
- `fleet auth status` under the opt-out prints a fixed stderr note (`KEYCHAIN_IGNORED`).
- Docs: README (stale "nothing writes a login yet" removed, flag and variable reworded), ADR-0097 amendment, ADR index row, `docs/decisions.md`.

## Tests
- login opt-out (flag and env): file written, keychain untouched, leftover line printed.
- logout under the opt-out with a Down keychain succeeds, deletes the file, revokes the file token.
- status opt-out reads the file and ignores the keychain token.
- config unit test for each parse class (yes, no, unset, bad).
- fmt and `clippy -p fleet-cli -p fleet-core --all-targets -D warnings` clean.

## Unverified
- Red-first not run on old code. The status stderr note has no test (stderr is not captured by the seam). Full verify and private-pattern scan left to the coordinator.
