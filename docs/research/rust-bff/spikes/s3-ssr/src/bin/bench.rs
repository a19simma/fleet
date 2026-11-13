//! Render latency bench: 20 warmup, 500 measured renders per payload.

use s3_ssr::Engine;
use serde_json::json;
use std::time::Instant;

fn pct(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

fn main() {
    let dist = std::env::var("WEB_DIST").unwrap_or_else(|_| "web/dist".into());
    let source = std::fs::read_to_string(format!("{dist}/ssr/ssr.js")).expect("bundle");
    let t = Instant::now();
    let mut engine = Engine::new(&source).expect("engine");
    println!("engine: {}", Engine::NAME);
    println!("engine init ms: {:.2}", t.elapsed().as_secs_f64() * 1e3);
    println!("| payload | n | p50 us | p99 us | max us |");
    println!("|---|---|---|---|---|");
    for n_items in [3usize, 200] {
        let items: Vec<String> = (0..n_items).map(|i| format!("item {i}")).collect();
        let props = json!({"title": "Bench", "items": items}).to_string();
        for _ in 0..20 {
            engine.render(&props).expect("warmup");
        }
        let mut samples = Vec::with_capacity(500);
        for _ in 0..500 {
            let t = Instant::now();
            let r = engine.render(&props).expect("render");
            samples.push(t.elapsed().as_secs_f64() * 1e6);
            std::hint::black_box(r);
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "| {n_items} items | {} | {:.0} | {:.0} | {:.0} |",
            samples.len(),
            pct(&samples, 0.5),
            pct(&samples, 0.99),
            samples[samples.len() - 1]
        );
    }
}
