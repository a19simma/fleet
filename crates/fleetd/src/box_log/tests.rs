use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::Redactor;
use fleet_core::box_log::{MAX_BOX_LOG_LINE_BYTES, MAX_JOB_TAIL_LINES};
use fleet_proto::v1::{BoxLogLevel, BoxLogUnit, ReportBoxLogRequest};
use tokio::sync::mpsc;
use tonic::Status;

use super::BoxLogBuffer;
use super::journal::{
    JournalSource, JournalctlSource, LineRead, MAX_ENTRY_BYTES, RawEntry, parse_entry,
    read_capped_line,
};
use super::ship::{Flushed, LogSink, Shipper, read_journal};

const CANARY: &str = "canary-secret-value-123";

struct Feed(mpsc::UnboundedReceiver<RawEntry>);

impl JournalSource for Feed {
    async fn next(&mut self) -> Option<RawEntry> {
        self.0.recv().await
    }
}

#[derive(Clone, Default)]
struct Sink {
    seen: Arc<Mutex<Vec<ReportBoxLogRequest>>>,
    fail: Arc<AtomicBool>,
}

impl Sink {
    fn reports(&self) -> Vec<ReportBoxLogRequest> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl LogSink for Sink {
    fn send(
        &self,
        request: ReportBoxLogRequest,
    ) -> impl Future<Output = Result<(), Status>> + Send {
        let result = if self.fail.load(Ordering::SeqCst) {
            Err(Status::unavailable("down"))
        } else {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            Ok(())
        };
        std::future::ready(result)
    }
}

fn entry(unit: BoxLogUnit, job: Option<&str>, level: BoxLogLevel, message: &str) -> RawEntry {
    RawEntry {
        unit,
        job: job.map(str::to_owned),
        level,
        message: message.to_owned(),
        cursor: None,
    }
}

fn fleetd(message: &str) -> RawEntry {
    entry(BoxLogUnit::Fleetd, None, BoxLogLevel::Info, message)
}

fn buffer() -> Arc<BoxLogBuffer> {
    Arc::new(BoxLogBuffer::new(&Redactor::new([CANARY])))
}

async fn settled(buffer: &BoxLogBuffer, lines: usize) {
    for _ in 0..200 {
        if buffer.len() >= lines {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_journal_line_reaches_the_sink_with_its_unit_and_level() {
    let buffer = buffer();
    let (tx, rx) = mpsc::unbounded_channel();
    let reader = tokio::spawn(read_journal(
        Feed(rx),
        Arc::clone(&buffer),
        std::future::pending(),
    ));
    tx.send(entry(
        BoxLogUnit::Enrol,
        None,
        BoxLogLevel::Error,
        "enrol failed",
    ))
    .ok();
    settled(&buffer, 1).await;
    let sink = Sink::default();
    let shipper = Shipper::new(Arc::clone(&buffer), sink.clone());
    assert_eq!(shipper.flush().await, Flushed::Sent);
    reader.abort();
    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].unit, i32::from(BoxLogUnit::Enrol));
    assert_eq!(reports[0].lines[0].level, i32::from(BoxLogLevel::Error));
    assert_eq!(reports[0].lines[0].text, "enrol failed");
    assert_eq!(shipper.flush().await, Flushed::Idle);
}

#[test]
fn the_ring_drops_its_oldest_lines_at_the_bound() {
    let buffer = BoxLogBuffer::new(&Redactor::default()).with_ring_bytes(1000);
    for n in 0..100 {
        buffer.push(fleetd(&format!("line {n:03}")));
    }
    let batch = buffer.take_batch().expect("a batch");
    assert!(batch.lines.len() < 30);
    assert_eq!(batch.lines.last().expect("a line").text, "line 099");
    assert_ne!(batch.lines[0].text, "line 000");
}

#[tokio::test(start_paused = true)]
async fn lines_wait_in_the_ring_until_the_sender_starts() {
    let buffer = buffer();
    let sink = Sink::default();
    buffer.push(fleetd("before enrolment"));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(sink.reports().len(), 0);
    assert_eq!(buffer.len(), 1);
    let shipper =
        Shipper::new(Arc::clone(&buffer), sink.clone()).with_period(Duration::from_secs(5));
    let task = tokio::spawn(shipper.run(std::future::pending()));
    tokio::time::sleep(Duration::from_secs(6)).await;
    task.abort();
    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].lines[0].text, "before enrolment");
}

#[test]
fn a_secret_is_redacted_before_the_line_is_cut_and_controls_are_cleaned() {
    let buffer = buffer();
    let padding = "x".repeat(MAX_BOX_LOG_LINE_BYTES - 10);
    buffer.push(fleetd(&format!("{padding}{CANARY}")));
    buffer.push(fleetd(&format!(
        "token fbx_{} \u{1b}[31mred",
        "ab".repeat(32)
    )));
    let batch = buffer.take_batch().expect("a batch");
    let all: String = batch.lines.iter().map(|l| l.text.clone()).collect();
    assert!(!all.contains(CANARY));
    assert!(!all.contains("canary-sec"));
    assert!(!all.contains("fbx_"));
    assert!(!all.contains('\u{1b}'));
    assert!(batch.lines[0].text.len() <= MAX_BOX_LOG_LINE_BYTES);
}

#[test]
fn a_failed_job_tail_is_the_job_unit_else_the_daemon_unit() {
    let buffer = buffer();
    for n in 0..(MAX_JOB_TAIL_LINES + 20) {
        buffer.push(entry(
            BoxLogUnit::Job,
            Some("j1"),
            BoxLogLevel::Info,
            &format!("job line {n}"),
        ));
    }
    buffer.push(fleetd(&format!("workspace could not be prepared {CANARY}")));
    let redactor = Redactor::new([CANARY]);
    let job = buffer.failure_tail("j1", &redactor).expect("job tail");
    assert_eq!(job.unit, i32::from(BoxLogUnit::Job));
    assert_eq!(job.lines.len(), MAX_JOB_TAIL_LINES);
    assert_eq!(
        job.lines.last().expect("a line").text,
        format!("job line {}", MAX_JOB_TAIL_LINES + 19)
    );
    let fallback = buffer.failure_tail("j2", &redactor).expect("daemon tail");
    assert_eq!(fallback.unit, i32::from(BoxLogUnit::Fleetd));
    assert!(
        fallback.lines[0]
            .text
            .contains("workspace could not be prepared")
    );
    assert!(!fallback.lines[0].text.contains(CANARY));
    assert!(buffer.failure_tail("j2", &redactor).is_some());
}

#[tokio::test]
async fn a_failing_send_neither_blocks_pushes_nor_grows_the_buffer() {
    let buffer = Arc::new(BoxLogBuffer::new(&Redactor::default()).with_ring_bytes(8 * 1024));
    let sink = Sink::default();
    sink.fail.store(true, Ordering::SeqCst);
    let shipper = Shipper::new(Arc::clone(&buffer), sink.clone());
    for round in 0..50 {
        for n in 0..100 {
            buffer.push(fleetd(&format!(
                "round {round} line {n} {}",
                "y".repeat(50)
            )));
        }
        assert_eq!(shipper.flush().await, Flushed::Failed);
        assert!(buffer.len() * 60 <= 8 * 1024 + 60);
    }
    assert_eq!(sink.reports().len(), 0);
    sink.fail.store(false, Ordering::SeqCst);
    assert_eq!(shipper.flush().await, Flushed::Sent);
    let sent = sink.reports();
    assert!(
        sent[0]
            .lines
            .last()
            .expect("a line")
            .text
            .starts_with("round 49 line 99")
    );
}

#[test]
fn hostile_journal_input_is_bounded_and_mapped() {
    let json = |text: &str| parse_entry(text.as_bytes());
    let parsed = json(
        r#"{"_SYSTEMD_UNIT":"fleet-agent@job-1.service","PRIORITY":"3","MESSAGE":"boom","__CURSOR":"s=abc;i=1"}"#,
    )
    .expect("entry");
    assert_eq!(parsed.unit, BoxLogUnit::Job);
    assert_eq!(parsed.job.as_deref(), Some("job-1"));
    assert_eq!(parsed.level, BoxLogLevel::Error);
    assert_eq!(parsed.cursor.as_deref(), Some("s=abc;i=1"));
    let init = json(
        r#"{"_SYSTEMD_UNIT":"init.scope","UNIT":"fleet-agent@j9.service","MESSAGE":"Failed"}"#,
    )
    .expect("pid 1 entry");
    assert_eq!(init.job.as_deref(), Some("j9"));
    let binary = json(r#"{"_SYSTEMD_UNIT":"fleetd.service","MESSAGE":[104,105,255]}"#)
        .expect("binary entry");
    assert_eq!(binary.message, "hi\u{fffd}");
    let bad_cursor = json(r#"{"_SYSTEMD_UNIT":"fleetd.service","MESSAGE":"m","__CURSOR":"--x y"}"#)
        .expect("entry");
    assert_eq!(bad_cursor.cursor, None);
    let bad_job =
        json(r#"{"_SYSTEMD_UNIT":"fleet-agent@a b.service","MESSAGE":"m"}"#).expect("entry");
    assert_eq!(bad_job.job, None);
    assert!(json(r#"{"_SYSTEMD_UNIT":"sshd.service","MESSAGE":"m"}"#).is_none());
    assert!(json("not json").is_none());
    assert!(json(r#"{"_SYSTEMD_UNIT":"fleetd.service","MESSAGE":null}"#).is_none());
    let huge = format!(
        r#"{{"_SYSTEMD_UNIT":"fleetd.service","MESSAGE":"{}"}}"#,
        "z".repeat(MAX_ENTRY_BYTES)
    );
    assert!(json(&huge).is_none());
    let argv = JournalctlSource::new("journalctl").argv();
    assert!(argv.iter().any(|a| a == "--lines=200"));
    assert_eq!(argv.iter().filter(|a| *a == "-u").count(), 9);
}

#[tokio::test]
async fn an_over_long_line_is_skipped_and_the_next_one_is_read() {
    let mut data = vec![b'a'; 100];
    data.push(b'\n');
    data.extend_from_slice(b"ok\n");
    let mut reader = tokio::io::BufReader::with_capacity(16, &data[..]);
    let (mut buf, mut skipping) = (Vec::new(), false);
    let first = read_capped_line(&mut reader, &mut buf, &mut skipping, 10)
        .await
        .expect("read");
    assert_eq!(first, LineRead::TooLong);
    buf.clear();
    let second = read_capped_line(&mut reader, &mut buf, &mut skipping, 10)
        .await
        .expect("read");
    assert_eq!(second, LineRead::Line);
    assert_eq!(buf, b"ok");
    let end = read_capped_line(&mut reader, &mut buf, &mut skipping, 10)
        .await
        .expect("read");
    assert_eq!(end, LineRead::Eof);
}
