//! The reader loop and the sender loop of the box guest log.
//!
//! The reader runs from fleetd start and fills the buffer, so lines from before enrolment wait in
//! the ring. The sender starts once the box has a token. It sends one batch per unit with
//! `ReportBoxLog`, every [`BATCH_PERIOD`], and never holds up a job: a failed send puts the batch
//! back and the ring drops its oldest lines when full.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use fleet_proto::v1::fleet_box_logs_client::FleetBoxLogsClient;
use fleet_proto::v1::{ReportBoxLogReply, ReportBoxLogRequest};
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

use super::journal::JournalSource;
use super::{Batch, BoxLogBuffer};
use crate::backoff::{Backoff, Random, SystemRandom};
use crate::token::Token;

/// Time between sends.
pub const BATCH_PERIOD: Duration = Duration::from_secs(5);

/// Longest one send may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Most batches one tick sends, so a busy journal cannot keep the sender in one tick.
pub const MAX_BATCHES_PER_TICK: usize = 8;

/// Where batches go.
pub trait LogSink: Send + Sync + 'static {
    /// Sends one report.
    fn send(&self, request: ReportBoxLogRequest)
    -> impl Future<Output = Result<(), Status>> + Send;
}

/// Sends reports to the server with the box token.
pub struct GrpcSink {
    channel: Channel,
    token: Token,
}

impl GrpcSink {
    /// A sink over `channel` that reads `token` on every call.
    #[must_use]
    pub const fn new(channel: Channel, token: Token) -> Self {
        Self { channel, token }
    }
}

impl LogSink for GrpcSink {
    async fn send(&self, request: ReportBoxLogRequest) -> Result<(), Status> {
        let authorization = self
            .token
            .header()
            .map_err(|_| Status::unauthenticated("token is not usable"))?;
        let mut request = Request::new(request);
        request
            .metadata_mut()
            .insert("authorization", authorization);
        let mut client = FleetBoxLogsClient::new(self.channel.clone());
        tokio::time::timeout(REQUEST_TIMEOUT, client.report_box_log(request))
            .await
            .map_err(|_| Status::deadline_exceeded("timed out"))?
            .map(|_: tonic::Response<ReportBoxLogReply>| ())
    }
}

/// Reads `source` into `buffer` until it ends or `stop` resolves.
pub async fn read_journal<S: JournalSource>(
    mut source: S,
    buffer: Arc<BoxLogBuffer>,
    stop: impl Future<Output = ()>,
) {
    tokio::pin!(stop);
    loop {
        let entry = tokio::select! {
            () = &mut stop => return,
            entry = source.next() => entry,
        };
        match entry {
            Some(entry) => buffer.push(entry),
            None => return,
        }
    }
}

/// How one flush ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flushed {
    /// Nothing was waiting.
    Idle,
    /// Every waiting batch up to the tick limit went out.
    Sent,
    /// A send failed and its batch went back.
    Failed,
}

/// Drains a buffer to a sink.
pub struct Shipper<K, R = SystemRandom> {
    buffer: Arc<BoxLogBuffer>,
    sink: K,
    period: Duration,
    backoff: Backoff<R>,
}

impl<K: LogSink> Shipper<K> {
    /// A shipper that sends every [`BATCH_PERIOD`].
    #[must_use]
    pub fn new(buffer: Arc<BoxLogBuffer>, sink: K) -> Self {
        Self::with_random(buffer, sink, SystemRandom::new())
    }
}

impl<K: LogSink, R: Random + Send + Sync> Shipper<K, R> {
    /// Like [`Shipper::new`] with a chosen random source for the backoff.
    #[must_use]
    pub fn with_random(buffer: Arc<BoxLogBuffer>, sink: K, random: R) -> Self {
        Self {
            buffer,
            sink,
            period: BATCH_PERIOD,
            backoff: Backoff::standard(random),
        }
    }

    /// Replaces the time between sends.
    #[must_use]
    pub const fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }

    /// Sends the waiting batches, oldest unit first, up to [`MAX_BATCHES_PER_TICK`].
    ///
    /// A refused batch (`InvalidArgument`, `PermissionDenied`) is dropped, since a resend gets
    /// the same answer. Any other failure puts the batch back.
    pub async fn flush(&self) -> Flushed {
        let mut sent = false;
        for _ in 0..MAX_BATCHES_PER_TICK {
            let Some(batch) = self.buffer.take_batch() else {
                break;
            };
            if batch.lines.is_empty() {
                continue;
            }
            match self.send(&batch).await {
                Ok(()) => sent = true,
                Err(code) if matches!(code, Code::InvalidArgument | Code::PermissionDenied) => {
                    tracing::warn!(?code, "box log batch refused, dropped");
                }
                Err(code) => {
                    tracing::warn!(?code, "box log report failed");
                    self.buffer.restore(batch);
                    return Flushed::Failed;
                }
            }
        }
        if sent { Flushed::Sent } else { Flushed::Idle }
    }

    async fn send(&self, batch: &Batch) -> Result<(), Code> {
        let request = ReportBoxLogRequest {
            unit: batch.unit.into(),
            lines: batch.lines.iter().map(super::Line::wire).collect(),
        };
        self.sink
            .send(request)
            .await
            .map_err(|status| status.code())
    }

    /// Flushes every period until `shutdown` resolves. After a failure the wait is the longer of
    /// the period and the next backoff delay. A send resets the backoff.
    pub async fn run(mut self, shutdown: impl Future<Output = ()> + Send) {
        tokio::pin!(shutdown);
        let mut wait = self.period;
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(wait) => {}
            }
            let flushed = tokio::select! {
                () = &mut shutdown => return,
                flushed = self.flush() => flushed,
            };
            wait = match flushed {
                Flushed::Failed => self.period.max(self.backoff.next_delay()),
                Flushed::Sent => {
                    self.backoff.reset();
                    self.period
                }
                Flushed::Idle => self.period,
            };
        }
    }
}
