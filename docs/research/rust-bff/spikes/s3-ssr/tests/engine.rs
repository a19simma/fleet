//! Engine render and module-state leak tests. Run per engine feature.

use s3_ssr::Engine;

fn bundle(name: &str) -> String {
    let dist = std::env::var("WEB_DIST").unwrap_or_else(|_| "web/dist".into());
    std::fs::read_to_string(format!("{dist}/{name}/ssr.js")).expect("bundle; run npm run build")
}

#[test]
fn renders_props_into_body() {
    let mut e = Engine::new(&bundle("ssr")).unwrap();
    let r = e.render(r#"{"title":"T<x>","items":["a","b"]}"#).unwrap();
    assert!(r.body.contains("<h1>T&lt;x></h1>"), "{}", r.body);
    assert!(r.body.contains("<li>a</li>") && r.body.contains("<li>b</li>"));
    assert!(r.body.contains("count is 0"));
}

#[test]
fn reused_instance_keeps_module_state() {
    let mut e = Engine::new(&bundle("ssr-leak")).unwrap();
    let a = e.render("{}").unwrap();
    let b = e.render("{}").unwrap();
    assert!(a.body.contains("renders:1"), "{}", a.body);
    assert!(b.body.contains("renders:2"), "{}", b.body);
}

#[test]
fn fresh_instance_per_render_does_not_leak() {
    let src = bundle("ssr-leak");
    let a = Engine::new(&src).unwrap().render("{}").unwrap();
    let b = Engine::new(&src).unwrap().render("{}").unwrap();
    assert!(a.body.contains("renders:1"), "{}", a.body);
    assert!(b.body.contains("renders:1"), "{}", b.body);
}

#[test]
fn engines_on_two_threads_are_independent() {
    let src = bundle("ssr-leak");
    let run = |src: String| {
        std::thread::spawn(move || {
            let mut e = Engine::new(&src).unwrap();
            e.render("{}").unwrap();
            e.render("{}").unwrap().body
        })
    };
    let (h1, h2) = (run(src.clone()), run(src));
    assert!(h1.join().unwrap().contains("renders:2"));
    assert!(h2.join().unwrap().contains("renders:2"));
}
