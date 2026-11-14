//! Connect server-streaming `Watch`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use connectrpc::{RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};

use crate::proto::s4::v1::{StreamService as Handler, WatchRequest, WatchResponse};

/// The heartbeat interval was zero.
#[derive(Debug)]
pub struct InvalidHeartbeat;

impl std::fmt::Display for InvalidHeartbeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("heartbeat interval must be non-zero")
    }
}

impl std::error::Error for InvalidHeartbeat {}

/// Streams `tick` and `heartbeat` messages until the client disconnects.
pub struct StreamService {
    heartbeat: Duration,
    active: Arc<AtomicUsize>,
}

struct OpenGuard(Arc<AtomicUsize>);

impl OpenGuard {
    fn open(active: &Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(active))
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Cursor {
    _open: OpenGuard,
    ticks_left: u32,
    seq: u64,
    heartbeat: Duration,
}

async fn next_message(
    mut cursor: Cursor,
) -> Option<(Result<WatchResponse, connectrpc::ConnectError>, Cursor)> {
    let kind = if cursor.ticks_left > 0 {
        cursor.ticks_left -= 1;
        "tick"
    } else {
        tokio::time::sleep(cursor.heartbeat).await;
        "heartbeat"
    };
    cursor.seq += 1;
    let message = WatchResponse {
        kind: kind.to_owned(),
        seq: cursor.seq,
        ..Default::default()
    };
    Some((Ok(message), cursor))
}

impl StreamService {
    /// Create a service that heartbeats every `heartbeat`.
    ///
    /// Each `Watch` call sends `count` `tick` messages at once, then one
    /// `heartbeat` per interval until the client disconnects. `seq` counts
    /// every message on the stream from 1.
    pub fn new(heartbeat: Duration) -> Result<Self, InvalidHeartbeat> {
        if heartbeat.is_zero() {
            return Err(InvalidHeartbeat);
        }
        Ok(Self {
            heartbeat,
            active: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Gauge of streams currently open.
    pub fn active_streams(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active)
    }
}

impl Handler for StreamService {
    async fn watch(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, WatchRequest>,
    ) -> ServiceResult<ServiceStream<impl connectrpc::Encodable<WatchResponse> + Send + use<>>>
    {
        let cursor = Cursor {
            _open: OpenGuard::open(&self.active),
            ticks_left: request.view().count,
            seq: 0,
            heartbeat: self.heartbeat,
        };
        let messages: ServiceStream<WatchResponse> =
            Box::pin(futures::stream::unfold(cursor, next_message));
        Response::ok(messages)
    }
}
