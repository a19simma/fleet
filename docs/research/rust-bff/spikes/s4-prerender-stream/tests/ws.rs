//! Websocket echo handshake policy over a real socket: Origin allowlist, session cookie.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use s4_prerender_stream::{StreamService, WsPolicy};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};

const WAIT: Duration = Duration::from_secs(10);
const ORIGIN: &str = "http://app.example";
const SESSION: &str = "s3cr3t-value";

struct Live {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start() -> Live {
    let policy = WsPolicy::new(
        vec![ORIGIN.to_owned(), "http://other.example".to_owned()],
        SESSION.to_owned(),
    )
    .expect("policy");
    let stream = StreamService::new(Duration::from_secs(1)).expect("interval");
    let app = s4_prerender_stream::app(stream, policy);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Live { addr, task }
}

async fn handshake(
    live: &Live,
    origin: Option<&str>,
    cookie: Option<&str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Error,
> {
    let mut req = format!("ws://{}/ws", live.addr)
        .into_client_request()
        .expect("request");
    if let Some(o) = origin {
        req.headers_mut()
            .insert("origin", o.parse().expect("origin"));
    }
    if let Some(c) = cookie {
        req.headers_mut()
            .insert("cookie", c.parse().expect("cookie"));
    }
    timeout(WAIT, connect_async(req))
        .await
        .expect("no timeout")
        .map(|(ws, _)| ws)
}

fn rejected_with(result: Result<impl Sized, Error>) -> u16 {
    match result {
        Err(Error::Http(res)) => res.status().as_u16(),
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("handshake succeeded"),
    }
}

fn good_cookie() -> String {
    format!("session={SESSION}")
}

#[test]
fn policy_rejects_empty_session() {
    assert!(WsPolicy::new(vec![ORIGIN.to_owned()], String::new()).is_err());
    assert!(WsPolicy::new(vec![ORIGIN.to_owned()], "x".to_owned()).is_ok());
}

#[tokio::test]
async fn allowed_origin_and_cookie_echo_text_and_binary() {
    let live = start().await;
    let mut ws = handshake(&live, Some(ORIGIN), Some(&good_cookie()))
        .await
        .expect("handshake");
    ws.send(Message::text("hello")).await.expect("send");
    let reply = timeout(WAIT, ws.next())
        .await
        .expect("reply")
        .expect("frame")
        .expect("ok");
    assert_eq!(reply, Message::text("hello"));
    ws.send(Message::binary(vec![1u8, 2, 3]))
        .await
        .expect("send");
    let reply = timeout(WAIT, ws.next())
        .await
        .expect("reply")
        .expect("frame")
        .expect("ok");
    assert_eq!(reply, Message::binary(vec![1u8, 2, 3]));
}

#[tokio::test]
async fn second_allowlisted_origin_is_accepted() {
    let live = start().await;
    let ws = handshake(&live, Some("http://other.example"), Some(&good_cookie())).await;
    assert!(ws.is_ok());
}

#[tokio::test]
async fn cookie_is_found_among_others() {
    let live = start().await;
    let jar = format!("a=b; session={SESSION}; c=d");
    assert!(handshake(&live, Some(ORIGIN), Some(&jar)).await.is_ok());
}

#[tokio::test]
async fn missing_origin_is_403() {
    let live = start().await;
    let status = rejected_with(handshake(&live, None, Some(&good_cookie())).await);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn foreign_origin_is_403() {
    let live = start().await;
    let status =
        rejected_with(handshake(&live, Some("http://evil.example"), Some(&good_cookie())).await);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn origin_match_is_exact() {
    let live = start().await;
    for origin in [
        "http://app.example.evil.example",
        "http://app.example:8080",
        "https://app.example",
        "HTTP://APP.EXAMPLE",
        "http://app.example/",
        "null",
        "",
    ] {
        let status = rejected_with(handshake(&live, Some(origin), Some(&good_cookie())).await);
        assert_eq!(status, 403, "origin {origin:?}");
    }
}

#[tokio::test]
async fn missing_cookie_is_401() {
    let live = start().await;
    let status = rejected_with(handshake(&live, Some(ORIGIN), None).await);
    assert_eq!(status, 401);
}

#[tokio::test]
async fn wrong_cookie_value_is_401() {
    let live = start().await;
    for cookie in [
        "session=wrong",
        "session=",
        "session=s3cr3t-value-extra",
        "session=s3cr3t",
        "xsession=s3cr3t-value",
        "session2=s3cr3t-value",
        "other=s3cr3t-value",
        "s3cr3t-value",
    ] {
        let status = rejected_with(handshake(&live, Some(ORIGIN), Some(cookie)).await);
        assert_eq!(status, 401, "cookie {cookie:?}");
    }
}

#[tokio::test]
async fn bad_origin_wins_over_bad_cookie() {
    let live = start().await;
    let status =
        rejected_with(handshake(&live, Some("http://evil.example"), Some("session=wrong")).await);
    assert_eq!(status, 403);
}
