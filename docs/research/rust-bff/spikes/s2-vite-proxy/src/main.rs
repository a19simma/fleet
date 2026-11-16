use std::{collections::HashMap, env, path::PathBuf, sync::Arc};

use axum::{
    Router,
    body::Body,
    extract::{
        FromRequestParts, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{
    self, client::IntoClientRequest, protocol::Message as UpMessage,
};
use tower_http::services::ServeDir;

const VITE_ORIGIN: &str = "127.0.0.1:5173";
const HMR_PROTOCOL: &str = "vite-hmr";

struct AppState {
    client: reqwest::Client,
    dev: bool,
    dist: PathBuf,
    dev_origin: String,
}

#[tokio::main]
async fn main() {
    let dev = env::var("MODE").map(|m| m != "prod").unwrap_or(true);
    let dist = PathBuf::from(env::var("DIST").unwrap_or_else(|_| "web/dist".into()));
    let dev_origin =
        env::var("DEV_ORIGIN").unwrap_or_else(|_| format!("http://{VITE_ORIGIN}"));
    let state = Arc::new(AppState {
        client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client"),
        dev,
        dist: dist.clone(),
        dev_origin,
    });

    let mut app = Router::new().route("/b", get(model_b));
    if dev {
        app = app.fallback(proxy);
    } else {
        app = app
            .route("/", get(model_b))
            .fallback_service(ServeDir::new(dist));
    }
    let app = app.with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3100")
        .await
        .expect("bind");
    println!("listening on 127.0.0.1:3100 dev={dev}");
    axum::serve(listener, app).await.expect("serve");
}

async fn model_b(State(st): State<Arc<AppState>>) -> Response {
    if st.dev {
        let o = &st.dev_origin;
        return Html(format!(
            "<!doctype html><html><head><meta charset=\"UTF-8\"><title>s2 model b</title>\
<script type=\"module\" src=\"{o}/@vite/client\"></script></head>\
<body><div id=\"app\"></div>\
<script type=\"module\" src=\"{o}/src/main.js\"></script></body></html>"
        ))
        .into_response();
    }
    match prod_html(&st.dist) {
        Ok(h) => Html(h).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

fn prod_html(dist: &std::path::Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(dist.join(".vite/manifest.json"))
        .map_err(|e| format!("manifest: {e}"))?;
    let m: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let map: HashMap<String, serde_json::Value> =
        serde_json::from_value(m).map_err(|e| e.to_string())?;
    let entry = map
        .values()
        .find(|v| v["isEntry"] == true)
        .ok_or("no entry in manifest")?;
    let mut head = String::new();
    let file = entry["file"].as_str().ok_or("entry.file")?;
    for css in entry["css"].as_array().into_iter().flatten().filter_map(|c| c.as_str()) {
        head.push_str(&format!("<link rel=\"stylesheet\" href=\"/{css}\">"));
    }
    for imp in entry["imports"].as_array().into_iter().flatten().filter_map(|c| c.as_str()) {
        if let Some(chunk) = map.get(imp) {
            if let Some(f) = chunk["file"].as_str() {
                head.push_str(&format!("<link rel=\"modulepreload\" href=\"/{f}\">"));
            }
            for css in chunk["css"].as_array().into_iter().flatten().filter_map(|c| c.as_str()) {
                head.push_str(&format!("<link rel=\"stylesheet\" href=\"/{css}\">"));
            }
        }
    }
    Ok(format!(
        "<!doctype html><html><head><meta charset=\"UTF-8\"><title>s2 model b</title>{head}\
<script type=\"module\" src=\"/{file}\"></script></head><body><div id=\"app\"></div></body></html>"
    ))
}

fn is_ws(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

async fn proxy(State(st): State<Arc<AppState>>, req: Request) -> Response {
    if is_ws(req.headers()) {
        return proxy_ws(req).await;
    }
    let (parts, body) = req.into_parts();
    let pq = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let url = format!("http://{VITE_ORIGIN}{pq}");
    let mut up = st.client.request(parts.method, url);
    for (k, v) in &parts.headers {
        if k == header::HOST || is_hop(k) {
            continue;
        }
        up = up.header(k, v);
    }
    up = up.header(header::HOST, VITE_ORIGIN);
    up = up.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("upstream: {e}")).into_response(),
    };
    let mut out = Response::builder().status(resp.status());
    for (k, v) in resp.headers() {
        if is_hop(k) {
            continue;
        }
        out = out.header(k, v);
    }
    out.body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|e| (StatusCode::BAD_GATEWAY, e.to_string()).into_response())
}

fn is_hop(k: &HeaderName) -> bool {
    matches!(
        k.as_str(),
        "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization" | "te"
            | "trailer" | "transfer-encoding" | "upgrade"
    )
}

async fn proxy_ws(req: Request) -> Response {
    let (mut parts, _body) = req.into_parts();
    let pq = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "/".into());
    let wants_hmr = parts
        .headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.trim() == HMR_PROTOCOL));
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let upgrade = if wants_hmr {
        upgrade.protocols([HMR_PROTOCOL])
    } else {
        upgrade
    };
    upgrade.on_upgrade(move |socket| async move {
        if let Err(e) = bridge(socket, pq, wants_hmr).await {
            eprintln!("ws bridge: {e}");
        }
    })
}

async fn bridge(client: WebSocket, pq: String, hmr: bool) -> Result<(), tungstenite::Error> {
    let mut up_req = format!("ws://{VITE_ORIGIN}{pq}").into_client_request()?;
    if hmr {
        up_req.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HMR_PROTOCOL.parse().expect("static"),
        );
    }
    up_req
        .headers_mut()
        .insert(header::ORIGIN, format!("http://{VITE_ORIGIN}").parse().expect("static"));
    let (up, _) = tokio_tungstenite::connect_async(up_req).await?;
    let (mut up_tx, mut up_rx) = up.split();
    let (mut cl_tx, mut cl_rx) = client.split();

    let to_up = async {
        while let Some(Ok(m)) = cl_rx.next().await {
            let out = match m {
                Message::Text(t) => UpMessage::Text(t.as_str().into()),
                Message::Binary(b) => UpMessage::Binary(b.to_vec().into()),
                Message::Ping(b) => UpMessage::Ping(b.to_vec().into()),
                Message::Pong(b) => UpMessage::Pong(b.to_vec().into()),
                Message::Close(_) => break,
            };
            if up_tx.send(out).await.is_err() {
                break;
            }
        }
        let _ = up_tx.close().await;
    };
    let to_client = async {
        while let Some(Ok(m)) = up_rx.next().await {
            let out = match m {
                UpMessage::Text(t) => Message::Text(t.as_str().into()),
                UpMessage::Binary(b) => Message::Binary(b.to_vec().into()),
                UpMessage::Ping(b) => Message::Ping(b.to_vec().into()),
                UpMessage::Pong(b) => Message::Pong(b.to_vec().into()),
                UpMessage::Close(_) => break,
                UpMessage::Frame(_) => continue,
            };
            if cl_tx.send(out).await.is_err() {
                break;
            }
        }
        let _ = cl_tx.close().await;
    };
    tokio::select! { _ = to_up => {}, _ = to_client => {} }
    Ok(())
}
