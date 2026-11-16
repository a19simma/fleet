//! The client routes the `SvelteKit` SPA under `web/src/routes` declares.

use crate::record_id::RecordId;

/// Every page route of the SPA, in `SvelteKit` route-id syntax with route
/// groups such as `(app)` removed.
///
/// A `[id]` segment takes a job id under the `RecordId` rule, the rule the
/// SPA's `isI64Id` applies before it loads a job.
pub const SPA_ROUTES: &[&str] = &[
    "/",
    "/account",
    "/boxes",
    "/jobs",
    "/jobs/[id]",
    "/jobs/[id]/timing",
    "/login",
];

const ID_PARAM: &str = "[id]";

/// True when `path` names a page in [`SPA_ROUTES`].
///
/// Segments compare exactly and case-sensitively against the raw,
/// undecoded path. One trailing slash is allowed, as the `SvelteKit` router
/// allows it; any other empty segment fails.
pub fn is_spa_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let segments: Vec<&str> = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split('/').collect()
    };
    if path != "/" && segments.is_empty() {
        return false;
    }
    SPA_ROUTES.iter().any(|route| {
        let pattern: Vec<&str> = route.split('/').filter(|s| !s.is_empty()).collect();
        pattern.len() == segments.len()
            && pattern.iter().zip(&segments).all(|(want, got)| {
                if *want == ID_PARAM {
                    RecordId::parse(got).is_some()
                } else {
                    want == got
                }
            })
    })
}

#[cfg(test)]
mod tests {
    use super::is_spa_route;

    #[test]
    fn known_routes_match() {
        for path in [
            "/",
            "/account",
            "/boxes",
            "/jobs",
            "/jobs/",
            "/jobs/42",
            "/jobs/42/",
            "/jobs/9223372036854775807",
            "/jobs/1/timing",
            "/jobs/1/timing/",
            "/login",
        ] {
            assert!(is_spa_route(path), "{path}");
        }
    }

    #[test]
    fn hostile_paths_do_not_match() {
        let long = format!("/jobs/{}", "1".repeat(4096));
        for path in [
            "",
            "jobs",
            "//",
            "/jobs//",
            "//jobs",
            "/jobs//42",
            "/jobs/42//timing",
            "/jobs%2F42",
            "/jobs/42%2Ftiming",
            "/jobs/%34%32",
            "/jobs/./42",
            "/jobs/../jobs",
            "/./jobs",
            "/jobs/.",
            "/Jobs",
            "/JOBS",
            "/jobs/42/Timing",
            "/Login",
            long.as_str(),
            "/jobs/9223372036854775808",
            "/jobs/0",
            "/jobs/01",
            "/jobs/+1",
            "/jobs/-1",
            "/jobs/1e3",
            "/jobs/\u{663}",
            "/jobs/\u{ff11}",
            "/j\u{f6}bs",
            "/jobs/42?x=1",
            "/jobs?",
            "/jobs/42/timing/extra",
            "/jobs/[id]",
            "/jobs\r\n",
            "/jobs\u{85}",
            "/jobs\u{2028}",
            "/jobs\\42",
            "/ jobs",
            "/jobs ",
            "/no/such/route",
            "/settings",
            "/(app)/jobs",
        ] {
            assert!(!is_spa_route(path), "{path:?}");
        }
    }
}
