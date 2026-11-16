//! `fleet batch show`: one column per profile, one row per figure.

use std::io::{Read, Write};

use fleet_proto::v1::fleet_batches_client::FleetBatchesClient;
use fleet_proto::v1::{
    GetBatchReply, GetBatchRequest, Job, JobEvent, JobEventKind, JobSummary, ReadJobEventsRequest,
    SubmitBatchRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

use super::{Bearer, CliError, Client, ELLIPSIS, Scrub, or_dash, state_name};

/// A `FleetBatches` client carrying the bearer token.
pub(crate) type BatchesClient = FleetBatchesClient<InterceptedService<Channel, Bearer>>;

/// Most profiles one batch holds. The server enforces the same figure; a test pins the two
/// together.
pub const MAX_BATCH_PROFILES: usize = 16;
/// Longest prompt in bytes. The server enforces the same figure; a test pins the two together.
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Length of a full commit id in hex characters.
const SHA_LEN: usize = 40;
/// Events asked for per page. The server cuts a larger request to its own maximum.
const EVENTS_PAGE: u32 = 1000;
/// Most event pages read per job. A job holds at most 2000 events, so this only stops a
/// server that never ends a walk.
const MAX_EVENT_PAGES: usize = 100;
/// Longest command shown, in characters, ellipsis included.
const CMD_WIDTH: usize = 60;
/// Printed for a stamp field the job never reported.
const UNKNOWN: &str = "unknown";
/// Printed in `missing` for a job that has no summary at all.
const NO_SUMMARY: &str = "no summary";

fn duration(ms: Option<u64>) -> String {
    ms.map_or_else(
        || "-".into(),
        |ms| {
            if ms < 1000 {
                format!("{ms}ms")
            } else {
                format!("{}.{}s", ms / 1000, ms % 1000 / 100)
            }
        },
    )
}

fn stamp(scrub: &Scrub, value: Option<&String>) -> String {
    value.map_or_else(|| UNKNOWN.into(), |v| scrub.free(v))
}

fn column(scrub: &Scrub, job: &Job) -> String {
    job.profile.as_ref().map_or_else(
        || "-".into(),
        |profile| format!("{}@{}", scrub.free(&profile.name), profile.version),
    )
}

fn from_summary(job: &Job, pick: impl Fn(&JobSummary) -> String) -> String {
    job.summary.as_ref().map_or_else(|| "-".into(), pick)
}

fn complete(job: &Job) -> String {
    from_summary(job, |s| if s.complete { "yes" } else { "no" }.into())
}

fn missing(scrub: &Scrub, job: &Job) -> String {
    job.summary.as_ref().map_or_else(
        || NO_SUMMARY.into(),
        |s| {
            if s.missing.is_empty() {
                "-".into()
            } else {
                s.missing
                    .iter()
                    .map(|name| scrub.free(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        },
    )
}

fn count(job: &Job, pick: impl Fn(&JobSummary) -> Option<u64>) -> String {
    from_summary(job, |s| or_dash(pick(s).as_ref()))
}

fn span(job: &Job, pick: impl Fn(&JobSummary) -> Option<u64>) -> String {
    from_summary(job, |s| duration(pick(s)))
}

fn stuck(scrub: &Scrub, job: &Job) -> String {
    from_summary(job, |s| {
        s.stuck_rule
            .as_ref()
            .map_or_else(|| "-".into(), |rule| scrub.free(rule))
    })
}

fn cost(job: &Job) -> String {
    from_summary(job, |s| {
        s.cost_est_usd
            .map_or_else(|| "-".into(), |usd| format!("{usd:.4}"))
    })
}

fn profile_hash(scrub: &Scrub, job: &Job) -> String {
    job.profile
        .as_ref()
        .map_or_else(|| "-".into(), |p| scrub.ident(&p.hash))
}

fn stamp_of(scrub: &Scrub, job: &Job, pick: impl Fn(&JobSummary) -> Option<&String>) -> String {
    stamp(scrub, job.summary.as_ref().and_then(pick))
}

fn row(
    out: &mut impl Write,
    name: &str,
    jobs: &[Job],
    cell: impl Fn(&Job) -> String,
) -> std::io::Result<()> {
    write!(out, "{name}")?;
    for job in jobs {
        write!(out, "\t{}", cell(job))?;
    }
    writeln!(out)
}

fn command(scrub: &Scrub, cmd: Option<&String>) -> String {
    let clean = cmd.map_or_else(|| "-".into(), |cmd| scrub.ident(cmd));
    if clean.chars().count() > CMD_WIDTH {
        let mut cut: String = clean.chars().take(CMD_WIDTH - 1).collect();
        cut.push(ELLIPSIS);
        cut
    } else {
        clean
    }
}

fn is_bash(event: &JobEvent) -> bool {
    event.kind() == JobEventKind::Tool && event.tool.as_deref() == Some("Bash")
}

/// Writes the comparison of a batch.
///
/// `events` holds the events of each job in the order of `reply.jobs`. A figure the job did
/// not observe prints as `-`, never as 0. A stamp field the job did not report prints as
/// `unknown`. A job with no summary prints `-` in every telemetry row and `no summary` in
/// `missing`.
///
/// # Errors
/// Returns the output error.
pub(crate) fn write_batch(
    out: &mut impl Write,
    scrub: &Scrub,
    reply: &GetBatchReply,
    events: &[Vec<JobEvent>],
) -> std::io::Result<()> {
    let jobs = &reply.jobs;
    writeln!(out, "batch: {}", scrub.ident(&reply.batch_id))?;
    writeln!(out, "repo: {}", scrub.ident(&reply.repo))?;
    writeln!(out, "base_sha: {}", scrub.ident(&reply.base_sha))?;
    row(out, "profile", jobs, |job| column(scrub, job))?;
    row(out, "outcome", jobs, |job| state_name(job).into())?;
    row(out, "cost_est_usd", jobs, cost)?;
    row(out, "turns", jobs, |job| count(job, |s| s.turns))?;
    row(out, "queue_wait", jobs, |job| {
        span(job, |s| s.queue_wait_ms)
    })?;
    row(out, "clone", jobs, |job| span(job, |s| s.clone_ms))?;
    row(out, "agent", jobs, |job| span(job, |s| s.duration_ms))?;
    row(out, "tool_calls", jobs, |job| count(job, |s| s.tool_calls))?;
    row(out, "tool_errors", jobs, |job| {
        count(job, |s| s.tool_errors)
    })?;
    row(out, "denials", jobs, |job| count(job, |s| s.denials))?;
    row(out, "stuck_rule", jobs, |job| stuck(scrub, job))?;
    row(out, "bundle_sha", jobs, |job| {
        stamp_of(scrub, job, |s| s.bundle_sha.as_ref())
    })?;
    row(out, "claude_version", jobs, |job| {
        stamp_of(scrub, job, |s| s.claude_version.as_ref())
    })?;
    row(out, "model", jobs, |job| {
        stamp_of(scrub, job, |s| s.model.as_ref())
    })?;
    row(out, "profile_hash", jobs, |job| profile_hash(scrub, job))?;
    row(out, "complete", jobs, complete)?;
    row(out, "missing", jobs, |job| missing(scrub, job))?;
    for (job, job_events) in jobs.iter().zip(events) {
        writeln!(out, "commands ({}):", column(scrub, job))?;
        let mut shown = 0_usize;
        for event in job_events.iter().filter(|event| is_bash(event)) {
            writeln!(
                out,
                "  {}\t{}",
                duration(event.dur_ms),
                command(scrub, event.cmd.as_ref())
            )?;
            shown += 1;
        }
        if shown == 0 {
            writeln!(out, "  -")?;
        }
    }
    Ok(())
}

async fn read_events(client: &mut Client, id: &str) -> Result<Vec<JobEvent>, CliError> {
    let mut all = Vec::new();
    let mut after: Option<u32> = None;
    for _ in 0..MAX_EVENT_PAGES {
        let reply = client
            .read_job_events(ReadJobEventsRequest {
                job_id: id.to_owned(),
                after_seq: after,
                limit: EVENTS_PAGE,
            })
            .await?
            .into_inner();
        let Some(last) = reply.events.last().map(|event| event.seq) else {
            break;
        };
        let stalled = after.is_some_and(|cursor| last <= cursor);
        all.extend(reply.events);
        if stalled {
            break;
        }
        after = Some(last);
    }
    Ok(all)
}

/// Fetches batch `id` and the events of each of its jobs, then writes the comparison.
///
/// # Errors
/// Returns [`CliError`] on a server error status or an output failure.
pub(crate) async fn show(
    batches: &mut BatchesClient,
    jobs: &mut Client,
    scrub: &Scrub,
    id: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = batches
        .get_batch(GetBatchRequest { batch_id: id })
        .await?
        .into_inner();
    let mut events = Vec::with_capacity(reply.jobs.len());
    for job in &reply.jobs {
        events.push(read_events(jobs, &job.job_id).await?);
    }
    write_batch(out, scrub, &reply, &events)?;
    Ok(())
}

fn read_prompt(prompt: String, stdin: &mut impl Read) -> Result<String, CliError> {
    let too_large = || CliError::Usage("prompt is too large".into());
    let text = if prompt == "-" {
        let mut raw = Vec::new();
        stdin
            .take(MAX_PROMPT_BYTES as u64 + 1)
            .read_to_end(&mut raw)?;
        String::from_utf8(raw).map_err(|_| CliError::Usage("prompt is not valid UTF-8".into()))?
    } else {
        prompt
    };
    if text.len() > MAX_PROMPT_BYTES {
        return Err(too_large());
    }
    if text.trim().is_empty() {
        return Err(CliError::Usage("prompt is empty".into()));
    }
    Ok(text)
}

fn parse_sha(base: &str) -> Result<(), CliError> {
    if base.len() == SHA_LEN && base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(CliError::Usage(
            "--base must be a full commit id of 40 lowercase hex characters".into(),
        ))
    }
}

fn parse_profiles(list: &str) -> Result<Vec<String>, CliError> {
    let names: Vec<String> = list.split(',').map(str::to_owned).collect();
    if names.iter().any(String::is_empty) {
        return Err(CliError::Usage(
            "--profiles must be comma-separated names with no empty entry".into(),
        ));
    }
    if names.len() > MAX_BATCH_PROFILES {
        return Err(CliError::Usage(format!(
            "--profiles takes at most {MAX_BATCH_PROFILES} names"
        )));
    }
    let mut seen = std::collections::HashSet::with_capacity(names.len());
    if !names.iter().all(|name| seen.insert(name.as_str())) {
        return Err(CliError::Usage("--profiles names must be distinct".into()));
    }
    Ok(names)
}

pub(crate) fn fresh_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let half = || {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.finish()
    };
    format!("cli-{:016x}{:016x}", half(), half())
}

/// The arguments of `fleet batch submit` after the fields were checked.
pub(crate) struct Submit {
    pub(crate) prompt: String,
    pub(crate) repo: String,
    pub(crate) base: String,
    pub(crate) profiles: String,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) agent: String,
    pub(crate) with_box_layer: bool,
}

/// Checks the flags of `fleet batch submit` before any connection is opened.
pub(crate) fn prepare(args: Submit, stdin: &mut impl Read) -> Result<SubmitBatchRequest, CliError> {
    let prompt = read_prompt(args.prompt, stdin)?;
    parse_sha(&args.base)?;
    let profiles = parse_profiles(&args.profiles)?;
    Ok(SubmitBatchRequest {
        idempotency_key: args.idempotency_key.unwrap_or_else(fresh_key),
        prompt,
        repo: args.repo,
        base_sha: args.base,
        repeats: 0,
        profiles,
        agent: args.agent,
        environment: String::new(),
        with_box_layer: args.with_box_layer,
    })
}

/// `fleet batch submit`: creates one job per profile and prints the batch and job ids.
pub(crate) async fn submit(
    client: &mut BatchesClient,
    scrub: &Scrub,
    request: SubmitBatchRequest,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let names = request.profiles.clone();
    let reply = client.submit_batch(request).await?.into_inner();
    writeln!(out, "batch: {}", scrub.ident(&reply.batch_id))?;
    writeln!(out, "created: {}", if reply.created { "yes" } else { "no" })?;
    for (name, id) in names.iter().zip(&reply.job_ids) {
        writeln!(out, "job: {}\t{}", scrub.ident(name), scrub.ident(id))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fleet_proto::v1::{JobState, ProfileRef};

    use super::*;

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn job(
        name: &str,
        version: u32,
        hash: &str,
        state: JobState,
        summary: Option<JobSummary>,
    ) -> Job {
        Job {
            job_id: format!("job-{name}"),
            state: state as i32,
            profile: Some(ProfileRef {
                name: name.into(),
                version,
                hash: hash.into(),
            }),
            summary,
            ..Job::default()
        }
    }

    fn bash(dur_ms: Option<u64>, cmd: &str) -> JobEvent {
        JobEvent {
            kind: JobEventKind::Tool as i32,
            tool: Some("Bash".into()),
            dur_ms,
            cmd: Some(cmd.into()),
            ..JobEvent::default()
        }
    }

    fn complete_job() -> (Job, Vec<JobEvent>) {
        let summary = JobSummary {
            turns: Some(12),
            duration_ms: Some(65_400),
            cost_est_usd: Some(0.1234),
            tool_calls: Some(30),
            tool_errors: Some(0),
            denials: Some(1),
            stuck_rule: Some("repeat_error".into()),
            bundle_sha: Some("b1".into()),
            claude_version: Some("2.1.289".into()),
            model: Some("m1".into()),
            complete: true,
            clone_ms: Some(800),
            queue_wait_ms: Some(1500),
            ..JobSummary::default()
        };
        let events = vec![
            bash(Some(1500), "cargo test"),
            JobEvent {
                kind: JobEventKind::Tool as i32,
                tool: Some("Read".into()),
                ..JobEvent::default()
            },
            bash(Some(20), "ls"),
        ];
        (
            job("alpha", 1, HASH_A, JobState::Succeeded, Some(summary)),
            events,
        )
    }

    fn no_summary_job() -> (Job, Vec<JobEvent>) {
        (job("beta", 2, HASH_B, JobState::Queued, None), Vec::new())
    }

    fn missing_hook_job() -> (Job, Vec<JobEvent>) {
        let summary = JobSummary {
            tool_calls: Some(3),
            complete: false,
            missing: vec!["hooks".into()],
            ..JobSummary::default()
        };
        (
            job("gamma", 1, HASH_C, JobState::Failed, Some(summary)),
            vec![bash(None, "make")],
        )
    }

    fn render(parts: Vec<(Job, Vec<JobEvent>)>) -> String {
        let (jobs, events): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
        let reply = GetBatchReply {
            batch_id: "batch1".into(),
            repo: "https://example.com/r.git".into(),
            base_sha: "0123456789abcdef0123456789abcdef01234567".into(),
            jobs,
            ..GetBatchReply::default()
        };
        let mut out = Vec::new();
        write_batch(&mut out, &Scrub::default(), &reply, &events).expect("write to a Vec");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn a_complete_job_prints_every_figure() {
        let text = render(vec![complete_job()]);
        assert_eq!(
            text,
            "batch: batch1\n\
             repo: https://example.com/r.git\n\
             base_sha: 0123456789abcdef0123456789abcdef01234567\n\
             profile\talpha@1\n\
             outcome\tSUCCEEDED\n\
             cost_est_usd\t0.1234\n\
             turns\t12\n\
             queue_wait\t1.5s\n\
             clone\t800ms\n\
             agent\t65.4s\n\
             tool_calls\t30\n\
             tool_errors\t0\n\
             denials\t1\n\
             stuck_rule\trepeat_error\n\
             bundle_sha\tb1\n\
             claude_version\t2.1.289\n\
             model\tm1\n\
             profile_hash\taaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             complete\tyes\n\
             missing\t-\n\
             commands (alpha@1):\n\
             \x20\x201.5s\tcargo test\n\
             \x20\x2020ms\tls\n"
        );
    }

    #[test]
    fn a_no_summary_job_prints_dashes_and_unknown_never_zero() {
        let text = render(vec![no_summary_job()]);
        assert_eq!(
            text,
            "batch: batch1\n\
             repo: https://example.com/r.git\n\
             base_sha: 0123456789abcdef0123456789abcdef01234567\n\
             profile\tbeta@2\n\
             outcome\tQUEUED\n\
             cost_est_usd\t-\n\
             turns\t-\n\
             queue_wait\t-\n\
             clone\t-\n\
             agent\t-\n\
             tool_calls\t-\n\
             tool_errors\t-\n\
             denials\t-\n\
             stuck_rule\t-\n\
             bundle_sha\tunknown\n\
             claude_version\tunknown\n\
             model\tunknown\n\
             profile_hash\tbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
             complete\t-\n\
             missing\tno summary\n\
             commands (beta@2):\n\
             \x20\x20-\n"
        );
    }

    #[test]
    fn a_missing_hook_job_keeps_unobserved_figures_as_dashes() {
        let text = render(vec![missing_hook_job()]);
        assert_eq!(
            text,
            "batch: batch1\n\
             repo: https://example.com/r.git\n\
             base_sha: 0123456789abcdef0123456789abcdef01234567\n\
             profile\tgamma@1\n\
             outcome\tFAILED\n\
             cost_est_usd\t-\n\
             turns\t-\n\
             queue_wait\t-\n\
             clone\t-\n\
             agent\t-\n\
             tool_calls\t3\n\
             tool_errors\t-\n\
             denials\t-\n\
             stuck_rule\t-\n\
             bundle_sha\tunknown\n\
             claude_version\tunknown\n\
             model\tunknown\n\
             profile_hash\tcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\n\
             complete\tno\n\
             missing\thooks\n\
             commands (gamma@1):\n\
             \x20\x20-\tmake\n"
        );
    }

    #[test]
    fn columns_follow_the_job_order() {
        let text = render(vec![complete_job(), no_summary_job(), missing_hook_job()]);
        assert!(
            text.contains("\nprofile\talpha@1\tbeta@2\tgamma@1\n"),
            "{text}"
        );
        assert!(text.contains("\nmissing\t-\tno summary\thooks\n"), "{text}");
        assert!(text.contains("\ncomplete\tyes\t-\tno\n"), "{text}");
    }

    #[test]
    fn hostile_server_text_and_long_commands_are_cleaned() {
        let (mut job, mut events) = complete_job();
        job.profile.as_mut().expect("profile").name = "a\u{1b}[31mb".into();
        events.push(bash(Some(5), &format!("{}\u{202E}x", "c".repeat(100))));
        let text = render(vec![(job, events)]);
        assert!(text.contains("\nprofile\ta[31mb@1\n"), "{text}");
        let long = format!("  5ms\t{}{ELLIPSIS}\n", "c".repeat(CMD_WIDTH - 1));
        assert!(text.ends_with(&long), "{text}");
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{202E}'),
            "{text:?}"
        );
    }

    #[test]
    fn commands_and_stuck_rule_are_scrubbed_of_the_token() {
        let secret = "client-token-0123456789";
        let (mut job, mut events) = complete_job();
        if let Some(summary) = job.summary.as_mut() {
            summary.stuck_rule = Some(format!("loop {secret}"));
        }
        events.push(bash(None, &format!("curl -H {secret}")));
        events.push(bash(None, "curl cli\u{200B}ent-token-\u{202E}0123456789"));
        let reply = GetBatchReply {
            batch_id: "b".into(),
            jobs: vec![job],
            ..GetBatchReply::default()
        };
        let mut out = Vec::new();
        write_batch(&mut out, &Scrub::new(Some(secret)), &reply, &[events]).expect("write");
        let text = String::from_utf8(out).expect("utf8");
        assert!(!text.contains("client-token"), "{text}");
        assert_eq!(text.matches("[REDACTED]").count(), 3, "{text}");
    }

    const TOKEN: &str = "client-token-0123456789";

    fn laden() -> String {
        format!("v-{TOKEN}")
    }

    fn render_laden(job: Job, reply: GetBatchReply, events: Vec<JobEvent>) -> String {
        let reply = GetBatchReply {
            jobs: vec![job],
            ..reply
        };
        let mut out = Vec::new();
        write_batch(&mut out, &Scrub::new(Some(TOKEN)), &reply, &[events]).expect("write to a Vec");
        String::from_utf8(out).expect("utf8")
    }

    fn summary_job(set: impl FnOnce(&mut JobSummary)) -> Job {
        let mut summary = JobSummary::default();
        set(&mut summary);
        job("p", 1, HASH_A, JobState::Failed, Some(summary))
    }

    fn assert_row(text: &str, expected: &str) {
        assert!(!text.contains("client-token"), "{text}");
        assert!(text.contains(expected), "{expected:?} not in {text}");
    }

    #[test]
    fn batch_bundle_sha_is_scrubbed_of_the_token() {
        let job = summary_job(|s| s.bundle_sha = Some(laden()));
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "bundle_sha\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_model_is_scrubbed_of_the_token() {
        let job = summary_job(|s| s.model = Some(laden()));
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "model\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_claude_version_is_scrubbed_of_the_token() {
        let job = summary_job(|s| s.claude_version = Some(laden()));
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "claude_version\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_stuck_rule_is_scrubbed_of_the_token() {
        let job = summary_job(|s| s.stuck_rule = Some(laden()));
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "stuck_rule\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_missing_names_are_scrubbed_of_the_token() {
        let job = summary_job(|s| s.missing = vec![laden()]);
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "missing\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_profile_name_is_scrubbed_of_the_token() {
        let job = job(&laden(), 1, HASH_A, JobState::Failed, None);
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "profile\tv-[REDACTED]@1\n",
        );
    }

    #[test]
    fn batch_profile_hash_is_scrubbed_of_the_token() {
        let job = job("p", 1, &laden(), JobState::Failed, None);
        assert_row(
            &render_laden(job, GetBatchReply::default(), vec![]),
            "profile_hash\tv-[REDACTED]\n",
        );
    }

    #[test]
    fn batch_header_fields_are_scrubbed_of_the_token() {
        let reply = GetBatchReply {
            batch_id: laden(),
            repo: laden(),
            base_sha: laden(),
            ..GetBatchReply::default()
        };
        let text = render_laden(job("p", 1, HASH_A, JobState::Failed, None), reply, vec![]);
        assert_row(&text, "batch: v-[REDACTED]\n");
        assert_row(&text, "repo: v-[REDACTED]\n");
        assert_row(&text, "base_sha: v-[REDACTED]\n");
    }

    #[test]
    fn batch_command_is_scrubbed_of_the_token() {
        let text = render_laden(
            job("p", 1, HASH_A, JobState::Failed, None),
            GetBatchReply::default(),
            vec![bash(Some(1), &format!("curl {TOKEN}"))],
        );
        assert_row(&text, "\tcurl [REDACTED]\n");
    }

    #[test]
    fn batch_command_cut_at_width_does_not_leak_a_token_prefix() {
        let cmd = format!("{}{TOKEN}", "x".repeat(55));
        let shown = command(&Scrub::new(Some(TOKEN)), Some(&cmd));
        assert!(!shown.contains("cli"), "{shown}");
        assert_eq!(shown.chars().count(), CMD_WIDTH);
    }

    #[test]
    fn batch_stamp_cut_at_200_does_not_leak_a_token_prefix() {
        let value = format!("{}{TOKEN}", "x".repeat(197));
        let shown = stamp(&Scrub::new(Some(TOKEN)), Some(&value));
        assert!(!shown.contains("cli"), "{shown}");
    }
}
