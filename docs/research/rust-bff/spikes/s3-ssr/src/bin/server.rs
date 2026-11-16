//! axum server rendering the Svelte bundle on a per-thread engine.

use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::get,
};
use s3_ssr::{Engine, page};
use serde_json::json;
use std::{cell::RefCell, collections::HashMap, path::PathBuf, sync::Arc};
use tower_http::services::ServeDir;

struct AppState {
    source: String,
    entry: String,
}

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
}

fn render(source: &str, props: &str) -> Result<s3_ssr::Rendered, String> {
    ENGINE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(Engine::new(source)?);
        }
        slot.as_mut().map_or_else(|| Err("engine missing".to_owned()), |e| e.render(props))
    })
}

async fn index(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let props = json!({"title": "Hello SSR", "items": ["alpha", "beta", "gamma"]}).to_string();
    let client_props = if q.contains_key("struct") {
        json!({"title": "Hello SSR", "items": []}).to_string()
    } else if q.contains_key("mismatch") {
        json!({"title": "Client Title", "items": ["alpha", "other"]}).to_string()
    } else {
        props.clone()
    };
    match render(&state.source, &props) {
        Ok(r) => Html(page::document(&r.head, &r.body, &client_props, &state.entry)).into_response(),
        Err(e) => {
            eprintln!("render failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "render failed").into_response()
        }
    }
}

#[tokio::main]
async fn main() {
    let dist = PathBuf::from(std::env::var("WEB_DIST").unwrap_or_else(|_| "web/dist".into()));
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".into());
    let source = std::fs::read_to_string(dist.join("ssr/ssr.js")).expect("read ssr bundle");
    let entry = page::client_entry(&dist).expect("manifest");
    let state = Arc::new(AppState { source, entry });
    let app = Router::new()
        .route("/", get(index))
        .nest_service("/assets", ServeDir::new(dist.join("client/assets")))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await.expect("bind");
    println!("listening on {}", listener.local_addr().expect("addr"));
    axum::serve(listener, app).await.expect("serve");
}
