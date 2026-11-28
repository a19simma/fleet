//! The global `--timing` and `--debug` flags.
//!
//! One [`Trace`] per run writes fixed-format lines to stderr, or to an injected buffer in tests.
//! A line holds a fixed label, an RPC path, the server host, a status code and durations. It
//! never holds a token, a header value, a message body or a file path.

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::Instant;
use tonic::codegen::{Service, http};
use tonic::transport::Channel;

/// Variable that switches `--debug` on when it is `1`, `true`, `yes` or `on`, in any case.
pub const DEBUG_VAR: &str = "FLEET_DEBUG";

/// A buffer standing in for stderr, so a test can read the lines.
pub type Buffer = Arc<Mutex<Vec<u8>>>;

/// How much a run prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Nothing.
    Off,
    /// One `timing:` line per step and a total.
    Timing,
    /// The `timing:` lines plus one `debug:` line per command and RPC.
    Debug,
}

impl Level {
    /// The level the flags and the `FLEET_DEBUG` value ask for. `--debug` and the variable
    /// win over `--timing`.
    #[must_use]
    pub fn from_flags(timing: bool, debug: bool, var: Option<&str>) -> Self {
        let var_on = var.is_some_and(|v| {
            let v = v.trim();
            ["1", "true", "yes", "on"]
                .iter()
                .any(|on| v.eq_ignore_ascii_case(on))
        });
        if debug || var_on {
            Self::Debug
        } else if timing {
            Self::Timing
        } else {
            Self::Off
        }
    }
}

/// Per-step stopwatch. Each [`Timer::mark`] prints one line with the time since the previous
/// mark and since the start. A line holds a fixed label and two durations.
#[derive(Debug)]
pub struct Timer {
    start: Instant,
    last: Instant,
    decimals: usize,
}

impl Timer {
    /// Starts the clock now.
    #[must_use]
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            last: now,
            decimals: 3,
        }
    }

    /// A timer on the clock that began at `start`, printing one decimal as the setup wizard did.
    #[must_use]
    pub fn wizard(start: Instant) -> Self {
        Self {
            start,
            last: Instant::now(),
            decimals: 1,
        }
    }

    /// Prints `label` with the time since the previous mark.
    ///
    /// # Errors
    /// Returns the write error of `out`.
    pub fn mark(&mut self, label: &str, out: &mut (impl Write + ?Sized)) -> std::io::Result<()> {
        let now = Instant::now();
        let step = now.duration_since(self.last);
        self.last = now;
        self.line(label, step, out)
    }

    /// Prints `label` with a measured `step`, leaving the previous-mark time alone.
    ///
    /// # Errors
    /// Returns the write error of `out`.
    pub fn line(
        &self,
        label: &str,
        step: Duration,
        out: &mut (impl Write + ?Sized),
    ) -> std::io::Result<()> {
        let total = Instant::now().duration_since(self.start);
        writeln!(
            out,
            "timing: {label} {:.*}s (at {:.*}s)",
            self.decimals,
            step.as_secs_f64(),
            self.decimals,
            total.as_secs_f64()
        )
    }

    /// Prints the total since the start.
    ///
    /// # Errors
    /// Returns the write error of `out`.
    pub fn finish(&self, out: &mut (impl Write + ?Sized)) -> std::io::Result<()> {
        writeln!(
            out,
            "timing: total {:.*}s",
            self.decimals,
            Instant::now().duration_since(self.start).as_secs_f64()
        )
    }
}

impl Default for Timer {
    fn default() -> Self {
        Self::new()
    }
}

struct Inner {
    level: Level,
    timer: Mutex<Timer>,
    sink: Option<Buffer>,
}

impl Inner {
    fn emit(&self, write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) {
        let _ = match &self.sink {
            Some(buffer) => {
                let mut guard = buffer.lock().unwrap_or_else(PoisonError::into_inner);
                write(&mut *guard)
            }
            None => write(&mut std::io::stderr().lock()),
        };
    }

    fn with_timer(&self, write: impl FnOnce(&mut Timer, &mut dyn Write) -> std::io::Result<()>) {
        self.emit(|out| {
            let mut timer = self.timer.lock().unwrap_or_else(PoisonError::into_inner);
            write(&mut timer, out)
        });
    }
}

/// The run's trace handle. Cheap to clone; an off handle does nothing.
#[derive(Clone)]
pub struct Trace(Option<Arc<Inner>>);

impl Trace {
    /// A handle that prints nothing.
    #[must_use]
    pub fn off() -> Self {
        Self(None)
    }

    /// A handle at `level`, writing to `sink` or to stderr when `sink` is `None`.
    #[must_use]
    pub fn new(level: Level, sink: Option<Buffer>) -> Self {
        if level == Level::Off {
            return Self::off();
        }
        Self(Some(Arc::new(Inner {
            level,
            timer: Mutex::new(Timer::new()),
            sink,
        })))
    }

    /// Prints one `timing:` line for the step that just ended.
    pub fn step(&self, label: &str) {
        if let Some(inner) = &self.0 {
            inner.with_timer(|timer, out| timer.mark(label, out));
        }
    }

    /// The instant the run's clock began; now when the handle is off.
    #[must_use]
    pub fn start(&self) -> Instant {
        self.0.as_ref().map_or_else(Instant::now, |inner| {
            inner
                .timer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .start
        })
    }

    /// Prints the `debug:` line for the command. `name` must be a fixed variant name.
    pub fn command(&self, name: &str) {
        if let Some(inner) = self.0.as_ref().filter(|i| i.level == Level::Debug) {
            inner.emit(|out| writeln!(out, "debug: command {name}"));
        }
    }

    /// Prints the total.
    pub fn finish(&self) {
        if let Some(inner) = &self.0 {
            inner.with_timer(|timer, out| timer.finish(out));
        }
    }

    fn rpc(&self, call: &Call, took: Duration) {
        let Some(inner) = &self.0 else { return };
        inner.with_timer(|timer, out| {
            timer.line(&format!("rpc {}", call.path), took, out)?;
            if inner.level == Level::Debug {
                writeln!(
                    out,
                    "debug: rpc {} host={} http={} {:.3}s",
                    call.path,
                    call.host,
                    call.http,
                    took.as_secs_f64()
                )?;
            }
            Ok(())
        });
    }
}

struct Call {
    path: String,
    host: String,
    http: String,
}

/// The host of `server`, without scheme, user info, port or path. `-` when it has none.
#[must_use]
pub fn host_of(server: &str) -> String {
    server
        .parse::<http::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_owned))
        .filter(|host| {
            host.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c))
        })
        .unwrap_or_else(|| "-".to_owned())
}

/// A [`Channel`] that times every call and reports it to a [`Trace`].
///
/// The duration runs from the call to the response headers. A reply stream keeps running after
/// that. Only the HTTP status is known then: the gRPC status travels in the trailers, which the
/// trace does not read. A transport failure shows `http=-`.
#[derive(Clone)]
pub struct TracedChannel {
    inner: Channel,
    trace: Trace,
    host: Arc<str>,
}

impl TracedChannel {
    /// Wraps `inner`; `host` comes from [`host_of`].
    #[must_use]
    pub fn new(inner: Channel, trace: Trace, host: &str) -> Self {
        Self {
            inner,
            trace,
            host: host.into(),
        }
    }
}

type Reply = http::Response<tonic::body::Body>;
type Fut = Pin<Box<dyn Future<Output = Result<Reply, tonic::transport::Error>> + Send>>;

impl Service<http::Request<tonic::body::Body>> for TracedChannel {
    type Response = Reply;
    type Error = tonic::transport::Error;
    type Future = Fut;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let path = request.uri().path().to_owned();
        let started = Instant::now();
        let future = self.inner.call(request);
        let trace = self.trace.clone();
        let host = self.host.to_string();
        Box::pin(async move {
            let result = future.await;
            let http = result.as_ref().map_or_else(
                |_| "-".to_owned(),
                |reply| reply.status().as_u16().to_string(),
            );
            trace.rpc(&Call { path, host, http }, started.elapsed());
            result
        })
    }
}
