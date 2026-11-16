# Mutation results

Scope: the lookup, header and CSP code in `src/lib.rs`. Each mutant changes one line (or one constant) on its own, runs the full `cargo test --no-fail-fast`, then restores the file with `git checkout`. A mutant counts as killed when any test fails. The mutation run was a throwaway script in scratch, not committed.

Total mutants: 44. Killed first time: 42. Survivors: 2. Skipped or build errors: 0.

Survivors and fixes:

- `resolve:trim leading slash`: no test passed a path with a leading slash to `resolve`, because `serve` trims first. Added `resolve_ignores_leading_slash`.
- `resolve:trailing-slash branch off`: the only trailing-slash test had just `a/index.html` in the file set, so skipping the branch changed nothing. Added `resolve_trailing_slash_skips_exact_and_html`, whose set also holds `a` and `a.html`.

The 4 `style-src-attr` mutants (last four rows) change `web/vite.config.js`, rebuild the web build, and run `cargo test --test lookup`. They are not in `src/lib.rs` because the header mirrors the meta policy SvelteKit writes from that file.

Both survivors were rerun after the new tests and are killed.

Request-driven stream and `--port` mutants, not counted in the totals above, each run on its own. First design of `src/stream.rs`: 13 mutants, 11 killed, 2 survived (`deadline <= wake` to `<`, an exact tie no timed wire test hits; `sleep_until(deadline)` dropped before the stream ends). Fixes: a pure `plan_wait` seam with a tie unit test in `src/stream.rs`, and a lower bound on elapsed time in `duration_ends_the_stream_even_when_the_heartbeat_is_longer`. After that, 6 `plan_wait` mutants (the tie one included, run with `cargo test --lib`) and 3 more were all killed. `src/main.rs`: 4 mutants, 3 killed by the unit tests; `let port = DEFAULT_PORT;` survives them and is killed by the first-run e2e driver (`server on <port> not ready`), which T24 replaced with the Playwright suite.

Out of scope: the handshake module of the first run was not mutated; it has since been removed. The `me:` and `app:me route` rows below mutated the JSON user route of the first run, which is also removed.

| Mutant | Result | First killing test |
| --- | --- | --- |
| resolve:trim leading slash | survived, then killed after new test | resolve_ignores_leading_slash |
| resolve:trim trailing slash | killed | resolve_trailing_slash_uses_directory_index |
| resolve:empty check negated | killed | immutable_asset_is_cached_forever (+9) |
| resolve:empty path candidate dropped | killed | resolve_empty_path_is_index (+1) |
| resolve:trailing-slash branch off | survived, then killed after new test | resolve_trailing_slash_skips_exact_and_html |
| resolve:trailing-slash candidate | killed | resolve_trailing_slash_uses_directory_index |
| resolve:exact candidate dropped | killed | extensionless_path_serves_html_file (+5) |
| resolve:.html candidate typo | killed | extensionless_path_serves_html_file (+1) |
| resolve:index candidate dropped | killed | resolve_uses_directory_index |
| resolve:find negated | killed | csp_hash_matches_inline_script (+16) |
| resolve:extension check negated | killed | csp_hash_matches_inline_script (+7) |
| resolve:fallback exists check dropped | killed | resolve_without_fallback_file_is_not_found |
| resolve:fallback check or | killed | missing_file_with_extension_is_404 (+3) |
| has_extension:contains negated | killed | csp_hash_matches_inline_script (+7) |
| has_extension:first segment | killed | missing_file_with_extension_is_404 (+3) |
| const FALLBACK | killed | resolve_dot_in_directory_name_still_falls_back (+2) |
| const INDEX | killed | resolve_empty_path_is_index (+3) |
| const IMMUTABLE value | killed | immutable_asset_is_cached_forever |
| const IMMUTABLE max-age | killed | immutable_asset_is_cached_forever |
| const NO_CACHE value | killed | html_extension_path_serves_file (+3) |
| const IMMUTABLE_PREFIX widened | killed | non_immutable_app_file_is_no_cache |
| const IMMUTABLE_PREFIX narrowed | killed | immutable_asset_is_cached_forever |
| const API_PREFIX | killed | unknown_api_path_is_404_not_fallback |
| csp:marker | killed | csp_for_extracts_meta_policy (+2) |
| csp:skip marker | killed | csp_for_extracts_meta_policy (+3) |
| csp:end quote | killed | csp_for_extracts_meta_policy (+2) |
| csp:default policy | killed | csp_for_unterminated_meta_is_locked_down (+1) |
| csp:frame-ancestors value | killed | csp_for_extracts_meta_policy (+3) |
| csp:separator | killed | csp_for_extracts_meta_policy (+2) |
| csp:fallback chain | killed | csp_for_unterminated_meta_is_locked_down (+1) |
| me:cache header | killed | api_me_returns_json_name |
| me:name | killed | api_me_returns_json_name |
| serve:api guard off | killed | unknown_api_path_is_404_not_fallback |
| serve:immutable negated | killed | html_extension_path_serves_file (+4) |
| serve:csp html-only negated | killed | csp_hash_matches_inline_script (+1) |
| serve:cache header insert | killed | html_extension_path_serves_file (+4) |
| serve:content-type insert | killed | html_extension_path_serves_file (+2) |
| serve:csp insert | killed | csp_hash_matches_inline_script (+1) |
| serve:resolve path | killed | extensionless_path_serves_html_file (+4) |
| app:me route | killed | api_me_returns_json_name |
| csp:style-src-attr directive removed | killed | html_csp_permits_announcer_style_hash_without_unsafe_inline |
| csp:style-src-attr adds unsafe-inline | killed | html_csp_permits_announcer_style_hash_without_unsafe_inline |
| csp:style-src-attr hash truncated | killed | html_csp_permits_announcer_style_hash_without_unsafe_inline |
| csp:style-src-attr unsafe-hashes dropped | killed | html_csp_permits_announcer_style_hash_without_unsafe_inline |

## Proxy path guards (`src/proxy.rs`)

Each mutant deletes or weakens one guard in `classify`, `visible` or `proxied` on a scratch copy of the spike, runs `cargo test --test proxy --no-fail-fast`, then restores the copy. The tracked file was never edited. The T8 worker recorded 11 mutants, 11 killed. Unverified: the scratch-copy run left no artifact and the gate did not re-run it. The hostile and raw tables collect every failing row before they assert, so the rows listed are every row that went red, not only the first.

| Guard | Mutation | Rows red | Red test |
| --- | --- | --- | --- |
| absolute form | delete the `scheme`/`authority` check | absolute form, absolute form to upstream | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| length cap | delete `target.len() > MAX_PROXY_PATH` | path 4097 bytes, query 4097 bytes | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| leading slash | `strip_prefix('/')?` to `.unwrap_or(uri.path())` | asterisk form (`OPTIONS *` answers 405) | raw_bytes_in_the_target_never_reach_upstream |
| empty segment | delete `return None` for an empty non-last segment | // leading, empty segment | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| visible: ASCII graphic | delete `is_ascii_graphic()` | CR, LF, CRLF, NEL, U+2028, U+2029, NUL, %00 alone, non-ASCII, space; raw NEL, raw U+2028, raw U+2029, raw non-ASCII | hostile_paths_get_400_with_fixed_text_and_no_upstream_request, raw_bytes_in_the_target_never_reach_upstream |
| visible: no `/` | drop `b'/'` from the refused bytes | %2f, %2F | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| visible: no `\` | drop `b'\\'` from the refused bytes | %5c, %5C; raw backslash, raw backslash dots | hostile_paths_get_400_with_fixed_text_and_no_upstream_request, raw_bytes_in_the_target_never_reach_upstream |
| visible: no `%` | drop `b'%'` from the refused bytes | lone %, bad escape, %252e%252e, %252f | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| dot segment | delete `decoded == b"."` | . | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| dot-dot segment | delete `decoded == b".."` | .., ../ before root, %2e%2e, %2E%2e, .%2e, %2e%2e in enroll, %2e%2e in passkey | hostile_paths_get_400_with_fixed_text_and_no_upstream_request |
| case-sensitive root | `PAGE_ROOTS.contains` to `eq_ignore_ascii_case` | /WORK, /Work/acme, /Pitfalls, /BOX-TOKENS (page roots only. Inferred from the match arm, no artifact: the passkey, static, logout and enroll variants match other arms) | case_variants_of_allowlisted_prefixes_fall_to_the_shell_unproxied |

Every row has a positive control: a near-identical path that the same request forwards, and the fake upstream records it.

Case variants of allowlisted prefixes are not 400. The match is exact and case-sensitive, so `/WORK` or `/passkey/LOGIN/start` is a valid path that falls to the shell (200 or 404) and is never proxied. The test asserts not 400, not the upstream body, and zero upstream requests.

Guarded by hyper, not by our code. These raw bytes never reach `classify`, so no mutant of `src/proxy.rs` can turn them red. The row asserts hyper's refusal (a 400 with an empty body, or a closed or reset connection; which one a client sees is a race) and zero upstream requests:

| Row | Outcome |
| --- | --- |
| raw CR | hyper refuses |
| raw LF | hyper refuses |
| raw CRLF | hyper refuses |
| raw NUL | hyper refuses |

Raw NEL, U+2028, U+2029, non-ASCII and backslash pass hyper's parser and reach `classify`, which answers 400 `Bad request`. Those rows are in the guarded table above.
