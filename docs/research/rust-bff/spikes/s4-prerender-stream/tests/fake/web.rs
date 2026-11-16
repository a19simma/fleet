//! Scripted fake of the fleet-server web router (port 7070) that records every request.
//!
//! [`FakeWeb::start`] serves every path and method on an ephemeral
//! `127.0.0.1` port. Each request is recorded as a [`Seen`] and answered with
//! the scripted [`Answer`]. A [`Answer::held`] reply sends its first chunk,
//! then waits for [`FakeWeb::release`] before the rest.
#![expect(
    unreachable_pub,
    reason = "each test binary mounts this module privately"
)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::Response,
};
use tokio::{net::TcpListener, sync::Notify};

const MAX_RECORDED_BODY: usize = 1 << 20;

/// One request as the fake received it.
#[derive(Clone, Debug)]
pub struct Seen {
    /// Request method.
    pub method: String,
    /// Path and query exactly as sent.
    pub target: String,
    /// Every header, names lowercase, in arrival order.
    pub headers: Vec<(String, String)>,
    /// Request body bytes.
    pub body: Vec<u8>,
}

impl Seen {
    /// Every value of header `name`.
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// The reply the fake gives to every request.
#[derive(Clone, Debug)]
pub struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    first: Vec<u8>,
    rest: Option<Vec<u8>>,
}

impl Answer {
    /// `status` with `headers` and a complete `body`.
    pub fn new(status: u16, headers: &[(&str, &str)], body: &str) -> Self {
        Self {
            status,
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            first: body.as_bytes().to_vec(),
            rest: None,
        }
    }

    /// 200 sending `first`, then `rest` only after [`FakeWeb::release`].
    pub fn held(first: &str, rest: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            first: first.as_bytes().to_vec(),
            rest: Some(rest.as_bytes().to_vec()),
        }
    }
}

struct Shared {
    seen: Mutex<Vec<Seen>>,
    answer: Mutex<Answer>,
    gate: Notify,
}

/// A running fake web router. Dropping it stops the server.
pub struct FakeWeb {
    addr: SocketAddr,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeWeb {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeWeb {
    /// Bind and serve, answering 200 `ok` until [`FakeWeb::answer`] scripts otherwise.
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            seen: Mutex::new(Vec::new()),
            answer: Mutex::new(Answer::new(200, &[], "ok")),
            gate: Notify::new(),
        });
        let app = Router::new().fallback(record).with_state(shared.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { addr, shared, task })
    }

    /// Base URL, `http://127.0.0.1:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Script the reply for every later request.
    pub fn answer(&self, answer: Answer) {
        *self
            .shared
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = answer;
    }

    /// Let a held reply send its rest.
    pub fn release(&self) {
        self.shared.gate.notify_one();
    }

    /// Requests received so far.
    pub fn seen(&self) -> Vec<Seen> {
        self.shared
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

async fn record(State(shared): State<Arc<Shared>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, MAX_RECORDED_BODY)
        .await
        .map(|b| b.to_vec())
        .unwrap_or_default();
    let seen = Seen {
        method: parts.method.to_string(),
        target: parts
            .uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        headers: parts
            .headers
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body,
    };
    shared
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(seen);
    let answer = shared
        .answer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let body = match answer.rest {
        None => Body::from(answer.first),
        Some(rest) => {
            let first = Bytes::from(answer.first);
            let rest = Bytes::from(rest);
            let gate = shared.clone();
            let chunks = futures::stream::unfold(0_u8, move |step| {
                let first = first.clone();
                let rest = rest.clone();
                let gate = gate.clone();
                async move {
                    match step {
                        0 => Some((Ok::<_, std::io::Error>(first), 1)),
                        1 => {
                            gate.gate.notified().await;
                            Some((Ok(rest), 2))
                        }
                        _ => None,
                    }
                }
            });
            Body::from_stream(chunks)
        }
    };
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::OK);
    for (name, value) in answer.headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) {
            res.headers_mut().append(n, v);
        }
    }
    res
}
