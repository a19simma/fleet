//! Drift check between the BFF's `SPA_ROUTES` and the `SvelteKit` routes on disk.

use std::collections::BTreeSet;
use std::path::Path;

use s4_prerender_stream::SPA_ROUTES;

const PAGE_FILES: [&str; 6] = [
    "+page.svelte",
    "+page.ts",
    "+page.js",
    "+page.server.ts",
    "+page.server.js",
    "+page.md",
];

fn is_group(segment: &str) -> bool {
    segment.starts_with('(') && segment.ends_with(')')
}

fn route_id(segments: &[String]) -> String {
    let kept: Vec<&str> = segments
        .iter()
        .map(String::as_str)
        .filter(|s| !is_group(s))
        .collect();
    format!("/{}", kept.join("/"))
}

fn walk(dir: &Path, segments: &mut Vec<String>, out: &mut BTreeSet<String>) -> std::io::Result<()> {
    let mut has_page = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            segments.push(name);
            walk(&entry.path(), segments, out)?;
            segments.pop();
        } else if PAGE_FILES.contains(&name.as_str()) {
            has_page = true;
        }
    }
    if has_page {
        out.insert(route_id(segments));
    }
    Ok(())
}

fn routes_on_disk() -> std::io::Result<BTreeSet<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/routes");
    let mut out = BTreeSet::new();
    walk(&root, &mut Vec::new(), &mut out)?;
    Ok(out)
}

fn drift(listed: &[&str], found: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
    let listed: BTreeSet<String> = listed.iter().map(|s| (*s).to_owned()).collect();
    (
        found.difference(&listed).cloned().collect(),
        listed.difference(found).cloned().collect(),
    )
}

#[test]
fn spa_route_list_matches_the_sveltekit_routes() -> std::io::Result<()> {
    let found = routes_on_disk()?;
    assert!(
        found.contains("/jobs/[id]") && found.len() > 1,
        "precondition: route discovery found {found:?}"
    );
    let (unlisted, stale) = drift(SPA_ROUTES, &found);
    assert!(
        unlisted.is_empty(),
        "routes missing from SPA_ROUTES: {unlisted:?}"
    );
    assert!(
        stale.is_empty(),
        "SPA_ROUTES entries with no page: {stale:?}"
    );
    Ok(())
}

#[test]
fn drift_check_goes_red_when_a_route_is_missing_from_the_list() -> std::io::Result<()> {
    let found = routes_on_disk()?;
    let short: Vec<&str> = SPA_ROUTES
        .iter()
        .copied()
        .filter(|r| *r != "/jobs/[id]/timing")
        .collect();
    assert_eq!(short.len() + 1, SPA_ROUTES.len());
    let (unlisted, stale) = drift(&short, &found);
    assert_eq!(unlisted, ["/jobs/[id]/timing"]);
    assert_eq!(stale, Vec::<String>::new());
    let mut extra = SPA_ROUTES.to_vec();
    extra.push("/settings");
    let (unlisted, stale) = drift(&extra, &found);
    assert_eq!(unlisted, Vec::<String>::new());
    assert_eq!(stale, ["/settings"]);
    Ok(())
}

#[test]
fn route_ids_drop_groups() {
    let segments = ["(app)", "jobs", "[id]"].map(str::to_owned);
    assert_eq!(route_id(&segments), "/jobs/[id]");
    assert_eq!(route_id(&[]), "/");
    assert_eq!(route_id(&["(app)".to_owned()]), "/");
}
