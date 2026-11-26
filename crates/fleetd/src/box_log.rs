//! Box guest log shipping (ADR-0128): the bounded buffer between the journal reader and the
//! sender, and the failure tail a job report carries.
//!
//! The reader ([`journal`]) feeds every line through [`BoxLogBuffer::push`], which replaces control
//! characters, redacts, then cuts to the shared line limit. The sender ([`ship`]) drains the
//! buffer in batches. The buffer is lossy and bounded: the ring drops its oldest line when full,
//! and `push` never blocks.

pub mod journal;
pub mod ship;

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, PoisonError};

use fleet_core::Redactor;
use fleet_core::box_log::{
    MAX_BOX_LOG_LINE_BYTES, MAX_BOX_LOG_LINES, MAX_BOX_LOG_REPORT_BYTES, MAX_JOB_TAIL_LINES,
    clean_log_line,
};
use fleet_proto::v1::{BoxLogLevel, BoxLogLine, BoxLogTail, BoxLogUnit};

/// Bytes of line text the ring holds before it drops its oldest lines.
pub const RING_BYTES: usize = 256 * 1024;

/// Jobs whose unit tail is kept. The oldest job is forgotten first.
pub const MAX_TRACKED_JOBS: usize = 16;

const LINE_OVERHEAD: usize = 32;

/// One cleaned, redacted journal line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The unit the line came from.
    pub unit: BoxLogUnit,
    /// The level the journal priority maps to.
    pub level: BoxLogLevel,
    /// The text, at most [`MAX_BOX_LOG_LINE_BYTES`] bytes, with no control character.
    pub text: String,
}

impl Line {
    fn cost(&self) -> usize {
        self.text.len() + LINE_OVERHEAD
    }

    fn wire(&self) -> BoxLogLine {
        BoxLogLine {
            level: self.level.into(),
            text: self.text.clone(),
        }
    }
}

/// Lines of one unit that fit one report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// The unit every line came from.
    pub unit: BoxLogUnit,
    /// Oldest first, within the report limits.
    pub lines: Vec<Line>,
}

#[derive(Default)]
struct Inner {
    ring: VecDeque<Line>,
    ring_bytes: usize,
    fleetd: VecDeque<Line>,
    jobs: VecDeque<(String, VecDeque<Line>)>,
}

/// The bounded buffer of journal lines, shared by the reader, the sender and the job runner.
pub struct BoxLogBuffer {
    inner: Mutex<Inner>,
    redactor: Redactor,
    ring_bytes: usize,
}

impl fmt::Debug for BoxLogBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxLogBuffer").finish_non_exhaustive()
    }
}

impl BoxLogBuffer {
    /// An empty buffer that redacts with `redactor` plus the box token and installation token
    /// shapes.
    #[must_use]
    pub fn new(redactor: &Redactor) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            redactor: redactor
                .clone()
                .with_box_tokens()
                .with_installation_tokens(),
            ring_bytes: RING_BYTES,
        }
    }

    /// Replaces the ring bound, [`RING_BYTES`] by default.
    #[must_use]
    pub const fn with_ring_bytes(mut self, bytes: usize) -> Self {
        self.ring_bytes = bytes;
        self
    }

    /// Cleans, redacts and cuts `entry`, then keeps it in the ring and in the tail of its unit.
    /// A line with no text left is dropped.
    pub fn push(&self, entry: journal::RawEntry) {
        let Some(text) = self.finish_text(&entry.message) else {
            return;
        };
        let line = Line {
            unit: entry.unit,
            level: entry.level,
            text,
        };
        let mut inner = self.lock();
        match (entry.unit, entry.job) {
            (BoxLogUnit::Job, Some(job)) => Self::keep_job(&mut inner, job, line.clone()),
            (BoxLogUnit::Fleetd, _) => {
                inner.fleetd.push_back(line.clone());
                if inner.fleetd.len() > MAX_JOB_TAIL_LINES {
                    inner.fleetd.pop_front();
                }
            }
            _ => {}
        }
        inner.ring_bytes += line.cost();
        inner.ring.push_back(line);
        self.trim(&mut inner);
        drop(inner);
    }

    fn keep_job(inner: &mut Inner, job: String, line: Line) {
        if let Some((_, lines)) = inner.jobs.iter_mut().find(|(id, _)| *id == job) {
            lines.push_back(line);
            if lines.len() > MAX_JOB_TAIL_LINES {
                lines.pop_front();
            }
            return;
        }
        if inner.jobs.len() >= MAX_TRACKED_JOBS {
            inner.jobs.pop_front();
        }
        inner.jobs.push_back((job, VecDeque::from([line])));
    }

    fn finish_text(&self, message: &str) -> Option<String> {
        let cleaned = clean_log_line(message);
        let redacted = self.redactor.redact_str(&cleaned);
        let text = cut(&redacted, MAX_BOX_LOG_LINE_BYTES);
        (!text.trim().is_empty()).then(|| text.to_owned())
    }

    fn trim(&self, inner: &mut Inner) {
        while inner.ring_bytes > self.ring_bytes {
            let Some(old) = inner.ring.pop_front() else {
                inner.ring_bytes = 0;
                return;
            };
            inner.ring_bytes = inner.ring_bytes.saturating_sub(old.cost());
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lines the ring holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().ring.len()
    }

    /// Whether the ring holds no line.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes the oldest line's unit and every line of that unit that fits one report, in order.
    /// Other units keep their place.
    pub fn take_batch(&self) -> Option<Batch> {
        let mut inner = self.lock();
        let unit = inner.ring.front()?.unit;
        let mut taken = Vec::new();
        let mut kept = VecDeque::with_capacity(inner.ring.len());
        let mut bytes = 0usize;
        let mut full = false;
        for line in std::mem::take(&mut inner.ring) {
            let fits = taken.len() < MAX_BOX_LOG_LINES
                && bytes + line.text.len() <= MAX_BOX_LOG_REPORT_BYTES;
            if line.unit == unit && !full && fits {
                bytes += line.text.len();
                inner.ring_bytes = inner.ring_bytes.saturating_sub(line.cost());
                taken.push(line);
            } else {
                full |= line.unit == unit;
                kept.push_back(line);
            }
        }
        inner.ring = kept;
        drop(inner);
        Some(Batch { unit, lines: taken })
    }

    /// Puts an unsent `batch` back in front of the ring, then drops the oldest lines over the
    /// bound.
    pub fn restore(&self, batch: Batch) {
        let mut inner = self.lock();
        for line in batch.lines.into_iter().rev() {
            inner.ring_bytes += line.cost();
            inner.ring.push_front(line);
        }
        self.trim(&mut inner);
        drop(inner);
    }

    /// The last lines of the unit that ran `job_id`, else of the daemon's own unit, cut to the
    /// job tail limits. `None` when neither holds a line.
    #[must_use]
    pub fn failure_tail(&self, job_id: &str, redactor: &Redactor) -> Option<BoxLogTail> {
        let inner = self.lock();
        let (unit, lines) = inner
            .jobs
            .iter()
            .find(|(id, lines)| id == job_id && !lines.is_empty())
            .map(|(_, lines)| (BoxLogUnit::Job, lines))
            .or_else(|| {
                (!inner.fleetd.is_empty()).then_some((BoxLogUnit::Fleetd, &inner.fleetd))
            })?;
        let mut kept: Vec<BoxLogLine> = Vec::new();
        let mut bytes = 0usize;
        for line in lines.iter().rev().take(MAX_JOB_TAIL_LINES) {
            let text = cut(&redactor.redact_str(&line.text), MAX_BOX_LOG_LINE_BYTES).to_owned();
            if bytes + text.len() > MAX_BOX_LOG_REPORT_BYTES {
                break;
            }
            bytes += text.len();
            kept.push(BoxLogLine {
                level: line.level.into(),
                text,
            });
        }
        kept.reverse();
        drop(inner);
        Some(BoxLogTail {
            unit: unit.into(),
            lines: kept,
        })
    }
}

fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests;
