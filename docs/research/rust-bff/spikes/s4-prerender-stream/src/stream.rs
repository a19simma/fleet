//! Connect server-streaming `Watch`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use connectrpc::{RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};

use crate::{
    LogLimits, MAX_LOG_STREAMS,
    proto::s4::v1::{StreamService as Handler, WatchRequest, WatchResponse},
};

/// Default heartbeat interval in ms, well under the 300 s gateway idle cut.
pub const HEARTBEAT_MS: u64 = 30_000;
/// Smallest heartbeat interval a request can ask for.
pub const MIN_HEARTBEAT: Duration = Duration::from_millis(10);
/// Largest heartbeat interval a request can ask for.
pub const MAX_HEARTBEAT: Duration = Duration::from_millis(60_000);
/// Longest stream duration a request can ask for.
pub const MAX_DURATION: Duration = Duration::from_millis(3_600_000);

/// Heartbeat interval for a request.
///
/// `0` keeps `default`. Any other value is clamped to
/// [`MIN_HEARTBEAT`]..=[`MAX_HEARTBEAT`].
pub fn effective_heartbeat(requested_ms: u32, default: Duration) -> Duration {
    if requested_ms == 0 {
        return default;
    }
    Duration::from_millis(u64::from(requested_ms)).clamp(MIN_HEARTBEAT, MAX_HEARTBEAT)
}

/// Stream duration for a request.
///
/// `0` is `None`, unbounded until the client disconnects. Any other value is
/// capped at [`MAX_DURATION`].
pub fn effective_duration(requested_ms: u32) -> Option<Duration> {
    if requested_ms == 0 {
        return None;
    }
    Some(Duration::from_millis(u64::from(requested_ms)).min(MAX_DURATION))
}

/// The heartbeat interval was zero.
#[derive(Debug)]
pub struct InvalidHeartbeat;

impl std::fmt::Display for InvalidHeartbeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("heartbeat interval must be non-zero")
    }
}

impl std::error::Error for InvalidHeartbeat {}

/// Streams `tick` and `heartbeat` messages until the client disconnects or the
/// requested duration passes.
pub struct StreamService {
    heartbeat: Duration,
    active: Arc<AtomicUsize>,
    log: LogLimits,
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
    deadline: Option<tokio::time::Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Heartbeat,
    End,
}

fn plan_wait(
    now: tokio::time::Instant,
    heartbeat: Duration,
    deadline: Option<tokio::time::Instant>,
) -> (tokio::time::Instant, Step) {
    let wake = now + heartbeat;
    match deadline {
        Some(deadline) if deadline <= wake => (deadline, Step::End),
        _ => (wake, Step::Heartbeat),
    }
}

async fn next_message(
    mut cursor: Cursor,
) -> Option<(Result<WatchResponse, connectrpc::ConnectError>, Cursor)> {
    let kind = if cursor.ticks_left > 0 {
        cursor.ticks_left -= 1;
        "tick"
    } else {
        let (wake, step) = plan_wait(
            tokio::time::Instant::now(),
            cursor.heartbeat,
            cursor.deadline,
        );
        tokio::time::sleep_until(wake).await;
        if step == Step::End {
            return None;
        }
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
    /// `heartbeat` per interval until the client disconnects. A request can
    /// override the interval with `heartbeat_ms` and end the stream cleanly
    /// after `duration_ms`; see [`effective_heartbeat`] and
    /// [`effective_duration`]. `seq` counts every message on the stream from 1.
    /// The same interval is the `LogService.Follow` heartbeat, with at most
    /// [`MAX_LOG_STREAMS`] follow streams open.
    pub fn new(heartbeat: Duration) -> Result<Self, InvalidHeartbeat> {
        if heartbeat.is_zero() {
            return Err(InvalidHeartbeat);
        }
        Ok(Self {
            heartbeat,
            active: Arc::new(AtomicUsize::new(0)),
            log: LogLimits::new(heartbeat, MAX_LOG_STREAMS),
        })
    }

    /// Cap concurrent `LogService.Follow` streams at `max` instead of [`MAX_LOG_STREAMS`].
    #[must_use]
    pub const fn with_max_log_streams(mut self, max: usize) -> Self {
        self.log = LogLimits::new(self.heartbeat, max);
        self
    }

    /// Limits for `LogService.Follow`: this service's heartbeat and the stream cap.
    pub const fn log_limits(&self) -> LogLimits {
        self.log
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
            heartbeat: effective_heartbeat(request.view().heartbeat_ms, self.heartbeat),
            deadline: effective_duration(request.view().duration_ms)
                .map(|d| tokio::time::Instant::now() + d),
        };
        let messages: ServiceStream<WatchResponse> =
            Box::pin(futures::stream::unfold(cursor, next_message));
        Response::ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_ends_at_the_deadline_when_it_comes_first_or_ties() {
        let now = tokio::time::Instant::now();
        let hb = Duration::from_millis(100);
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(plan_wait(now, hb, None), (at(100), Step::Heartbeat));
        assert_eq!(
            plan_wait(now, hb, Some(at(101))),
            (at(100), Step::Heartbeat)
        );
        assert_eq!(plan_wait(now, hb, Some(at(100))), (at(100), Step::End));
        assert_eq!(plan_wait(now, hb, Some(at(99))), (at(99), Step::End));
        assert_eq!(plan_wait(now, hb, Some(at(0))), (at(0), Step::End));
    }
}
