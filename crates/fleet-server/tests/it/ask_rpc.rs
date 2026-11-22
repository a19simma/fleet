//! The ask RPCs end to end over a real store (ADR-0101, ADR-0102): the server half of the
//! answer-from-phone journey with a fake job client, the state machine, caps, owner scope and
//! the box-token boundary. They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::time::{Duration, Instant};

use fleet_core::BoxName;
use fleet_proto::v1::fleet_ask_worker_server::FleetAskWorker;
use fleet_proto::v1::fleet_asks_server::FleetAsks;
use fleet_proto::v1::{
    AnswerAskRequest, AskState, GetAskImageRequest, GetAskRequest, ListAsksRequest, PollAskReply,
    PollAskRequest, SubmitAskReply, SubmitAskRequest, SubmitJobRequest,
};
use fleet_server::ask::Asks;
use fleet_server::auth::{BoxCaller, Caller, Credential};
use fleet_server::reaper::reap_pass;
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request, Status};

fn bx() -> String {
    format!("box-{}", 1)
}

fn other_bx() -> String {
    format!("box-{}", 2)
}

const DECISION: &str = r#"{"kind":"decision","key":"d1","question":"Which store?","options":[{"key":"pg","label":"Postgres"},{"key":"sqlite","label":"SQLite"}],"recommended_key":"pg","default_key":"pg"}"#;

const PLAN: &str = r#"{"kind":"plan","summary":"Add asks","steps":[{"key":"s1","title":"Schema","risk":"low"},{"key":"s2","title":"Service","risk":"medium","depends_on":["s1"]}],"open_decisions":[{"key":"d1","question":"Which store?","options":[{"key":"pg","label":"Postgres"},{"key":"sqlite","label":"SQLite"}],"affects_step_keys":["s1"]}]}"#;

struct World {
    svc: FleetService,
    pool: PgPool,
    alice: i64,
    bob: i64,
    job: String,
    keys: u32,
}

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world(pool: PgPool) -> World {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let job = store
        .submit_job_for(
            Some(alice),
            &SubmitJobRequest {
                idempotency_key: "a".to_owned(),
                prompt: "p".to_owned(),
                repo: "https://example.com/o/r.git".to_owned(),
                base_ref: "main".to_owned(),
                open_pr: false,
                agent: String::new(),
                profile: String::new(),
                environment: String::new(),
                platform_off: false,
                claude_login: String::new(),
            },
        )
        .await
        .unwrap()
        .job_id;
    store
        .claim_job_for(&BoxName::new(&bx()).unwrap(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    World {
        svc: FleetService::new(store),
        pool,
        alice,
        bob,
        job,
        keys: 0,
    }
}

fn from_box<T>(user_id: i64, name: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: name.to_owned(),
    });
    request
}

fn from_user<T>(user_id: i64, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(Caller {
        user_id,
        is_admin: false,
    });
    request.extensions_mut().insert(Credential::Session);
    request
}

fn refused<T: std::fmt::Debug>(result: Result<T, Status>, code: Code, message: &str) {
    let status = result.unwrap_err();
    assert_eq!(status.code(), code, "{status:?}");
    assert_eq!(status.message(), message);
}

impl World {
    async fn relax(&self) {
        sqlx::query("UPDATE ask_version SET created_at = created_at - interval '1 minute'")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn release(&self) {
        sqlx::query(
            "UPDATE ask SET held_until = now() - interval '1 second' WHERE held_until IS NOT NULL",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn submit_request(&mut self, ask_id: Option<&str>, spec: &str) -> SubmitAskRequest {
        self.keys += 1;
        SubmitAskRequest {
            job_id: self.job.clone(),
            attempt: 1,
            r#box: bx(),
            idempotency_key: format!("k{}", self.keys),
            ask_id: ask_id.map(str::to_owned),
            spec_json: spec.to_owned(),
        }
    }

    async fn submit(&mut self, spec: &str) -> Result<SubmitAskReply, Status> {
        self.relax().await;
        let message = self.submit_request(None, spec);
        let request = from_box(self.alice, &bx(), message);
        self.svc
            .submit_ask(request)
            .await
            .map(tonic::Response::into_inner)
    }

    async fn submit_next(&mut self, ask_id: &str, spec: &str) -> Result<SubmitAskReply, Status> {
        self.relax().await;
        let message = self.submit_request(Some(ask_id), spec);
        let request = from_box(self.alice, &bx(), message);
        self.svc
            .submit_ask(request)
            .await
            .map(tonic::Response::into_inner)
    }

    async fn poll(&self, ask_id: &str, version: u32, wait_s: u32) -> Result<PollAskReply, Status> {
        let request = from_box(
            self.alice,
            &bx(),
            PollAskRequest {
                job_id: self.job.clone(),
                attempt: 1,
                r#box: bx(),
                ask_id: ask_id.to_owned(),
                version,
                wait_s,
            },
        );
        self.svc
            .poll_ask(request)
            .await
            .map(tonic::Response::into_inner)
    }

    async fn answer(&self, ask_id: &str, version: u32, outcome: &str) -> Result<AskState, Status> {
        let request = from_user(
            self.alice,
            AnswerAskRequest {
                ask_id: ask_id.to_owned(),
                version,
                outcome_json: outcome.to_owned(),
            },
        );
        self.svc
            .answer_ask(request)
            .await
            .map(|r| AskState::try_from(r.into_inner().state).unwrap())
    }

    async fn get(
        &self,
        user_id: i64,
        ask_id: &str,
    ) -> Result<fleet_proto::v1::GetAskReply, Status> {
        self.svc
            .get_ask(from_user(
                user_id,
                GetAskRequest {
                    ask_id: ask_id.to_owned(),
                },
            ))
            .await
            .map(tonic::Response::into_inner)
    }
}

#[sqlx::test]
async fn an_answer_from_the_phone_reaches_the_job_after_the_undo_window(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    assert_eq!(ask.version, 1);

    let listed = w
        .svc
        .list_asks(from_user(w.alice, ListAsksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.asks.len(), 1);
    assert_eq!(listed.asks[0].ask_id, ask.ask_id);
    assert_eq!(listed.asks[0].job_id, w.job);
    assert_eq!(listed.asks[0].title, "Which store?");

    let started = Instant::now();
    let waiting = w.poll(&ask.ask_id, 1, 1).await.unwrap();
    assert_eq!(waiting.state(), AskState::Open);
    assert!(waiting.outcome_json.is_none());
    assert!(started.elapsed() >= Duration::from_millis(900));

    let state = w
        .answer(
            &ask.ask_id,
            1,
            r#"{"outcome":"pick","key":"sqlite","note":"fewer moving parts"}"#,
        )
        .await
        .unwrap();
    assert_eq!(state, AskState::Answered);

    let held = w.poll(&ask.ask_id, 1, 0).await.unwrap();
    assert_eq!(held.state(), AskState::Open);
    assert!(held.outcome_json.is_none());

    w.release().await;
    let delivered = w.poll(&ask.ask_id, 1, 0).await.unwrap();
    assert_eq!(delivered.state(), AskState::Answered);
    let outcome: serde_json::Value =
        serde_json::from_str(delivered.outcome_json.as_deref().unwrap()).unwrap();
    assert_eq!(outcome["outcome"], "pick");
    assert_eq!(outcome["key"], "sqlite");
    assert_eq!(outcome["note"], "fewer moving parts");

    let shown = w.get(w.alice, &ask.ask_id).await.unwrap();
    assert_eq!(shown.decided_by.as_deref(), Some("user"));
    assert_eq!(shown.versions.len(), 1);
}

#[sqlx::test]
async fn a_poll_that_started_before_the_answer_returns_once_the_window_passes(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    w.answer(&ask.ask_id, 1, r#"{"outcome":"dismiss"}"#)
        .await
        .unwrap();
    let release = {
        let pool = w.pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            sqlx::query("UPDATE ask SET held_until = now()")
                .execute(&pool)
                .await
                .unwrap();
        })
    };
    let polled = w.poll(&ask.ask_id, 1, 10).await.unwrap();
    release.await.unwrap();
    assert_eq!(polled.state(), AskState::Dismissed);
}

#[sqlx::test]
async fn a_stale_or_repeated_answer_is_refused(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    refused(
        w.answer(&ask.ask_id, 2, r#"{"outcome":"dismiss"}"#).await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_STALE,
    );
    w.answer(&ask.ask_id, 1, r#"{"outcome":"pick","key":"pg"}"#)
        .await
        .unwrap();
    refused(
        w.answer(&ask.ask_id, 1, r#"{"outcome":"pick","key":"sqlite"}"#)
            .await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_STALE,
    );
}

#[sqlx::test]
async fn a_revoked_answer_leaves_the_ask_open(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    w.answer(&ask.ask_id, 1, r#"{"outcome":"pick","key":"pg"}"#)
        .await
        .unwrap();
    let asks = Asks::new(w.pool.clone());
    asks.revoke(w.alice, &ask.ask_id, 1).await.unwrap();
    let again = w.poll(&ask.ask_id, 1, 0).await.unwrap();
    assert_eq!(again.state(), AskState::Open);
    assert_eq!(
        w.answer(&ask.ask_id, 1, r#"{"outcome":"pick","key":"sqlite"}"#)
            .await
            .unwrap(),
        AskState::Answered
    );
    w.release().await;
    assert!(asks.revoke(w.alice, &ask.ask_id, 1).await.is_err());
}

#[sqlx::test]
async fn a_reroll_makes_a_new_version_and_stops_at_the_cap(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    let mut version = 1;
    for round in 1..=3 {
        w.answer(
            &ask.ask_id,
            version,
            r#"{"outcome":"reroll","feedback":"more options"}"#,
        )
        .await
        .unwrap();
        w.release().await;
        let polled = w.poll(&ask.ask_id, version, 0).await.unwrap();
        assert_eq!(polled.state(), AskState::Rerolling, "round {round}");
        assert!(polled.outcome_json.unwrap().contains("more options"));
        let next = w.submit_next(&ask.ask_id, DECISION).await.unwrap();
        assert_eq!(next.ask_id, ask.ask_id);
        version = next.version;
        assert_eq!(version, round + 1);
    }
    refused(
        w.answer(&ask.ask_id, version, r#"{"outcome":"reroll"}"#)
            .await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_REROLL_CAP,
    );
    let shown = w.get(w.alice, &ask.ask_id).await.unwrap();
    assert_eq!(shown.versions.len(), 4);
    assert_eq!(shown.ask.unwrap().reroll_count, 3);
}

#[sqlx::test]
async fn a_repeated_idempotency_key_replays_the_first_reply(pool: PgPool) {
    let mut w = world(pool).await;
    let message = w.submit_request(None, DECISION);
    let first = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), message.clone()))
        .await
        .unwrap()
        .into_inner();
    let second = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), message))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(first, second);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ask")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[sqlx::test]
async fn the_ask_caps_and_the_submit_interval_refuse(pool: PgPool) {
    let mut w = world(pool).await;
    let message = w.submit_request(None, DECISION);
    w.svc
        .submit_ask(from_box(w.alice, &bx(), message))
        .await
        .unwrap();
    let message = w.submit_request(None, DECISION);
    refused(
        w.svc.submit_ask(from_box(w.alice, &bx(), message)).await,
        Code::ResourceExhausted,
        fleet_proto::ERR_ASK_LIMIT,
    );
    w.submit(DECISION).await.unwrap();
    w.submit(DECISION).await.unwrap();
    refused(
        w.submit(DECISION).await,
        Code::ResourceExhausted,
        fleet_proto::ERR_ASK_LIMIT,
    );
}

#[sqlx::test]
async fn the_lifetime_cap_and_the_user_cap_refuse(pool: PgPool) {
    let mut w = world(pool).await;
    for n in 0..20 {
        sqlx::query(
            "INSERT INTO ask (ask_id, job_id, attempt, user_id, kind, state, title, expires_at) \
             VALUES ($1, $2, 1, $3, 'decision', 'answered', 't', now())",
        )
        .bind(format!("old{n}"))
        .bind(&w.job)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    refused(
        w.submit(DECISION).await,
        Code::ResourceExhausted,
        fleet_proto::ERR_ASK_LIMIT,
    );
    sqlx::query("DELETE FROM ask")
        .execute(&w.pool)
        .await
        .unwrap();
    let store = Store::new(w.pool.clone());
    for n in 0..17 {
        let other = store
            .submit_job_for(
                Some(w.alice),
                &SubmitJobRequest {
                    idempotency_key: format!("extra{n}"),
                    prompt: "p".to_owned(),
                    repo: "https://example.com/o/r.git".to_owned(),
                    base_ref: "main".to_owned(),
                    open_pr: false,
                    agent: String::new(),
                    profile: String::new(),
                    environment: String::new(),
                    platform_off: false,
                    claude_login: String::new(),
                },
            )
            .await
            .unwrap()
            .job_id;
        for m in 0..3 {
            sqlx::query(
                "INSERT INTO ask (ask_id, job_id, attempt, user_id, kind, state, title, expires_at) \
                 VALUES ($1, $2, 1, $3, 'decision', 'open', 't', now() + interval '1 hour')",
            )
            .bind(format!("open{n}-{m}"))
            .bind(&other)
            .bind(w.alice)
            .execute(&w.pool)
            .await
            .unwrap();
        }
    }
    sqlx::query("UPDATE ask SET state = 'answered' WHERE ask_id IN ('open0-0','open0-1')")
        .execute(&w.pool)
        .await
        .unwrap();
    w.submit(DECISION).await.unwrap();
    refused(
        w.submit(DECISION).await,
        Code::ResourceExhausted,
        fleet_proto::ERR_ASK_LIMIT,
    );
}

#[sqlx::test]
async fn another_user_sees_and_answers_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    let listed = w
        .svc
        .list_asks(from_user(w.bob, ListAsksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.asks.len(), 0);
    refused(
        w.get(w.bob, &ask.ask_id).await,
        Code::NotFound,
        fleet_proto::ERR_ASK_NOT_FOUND,
    );
    let request = from_user(
        w.bob,
        AnswerAskRequest {
            ask_id: ask.ask_id.clone(),
            version: 1,
            outcome_json: r#"{"outcome":"dismiss"}"#.to_owned(),
        },
    );
    refused(
        w.svc.answer_ask(request).await,
        Code::NotFound,
        fleet_proto::ERR_ASK_NOT_FOUND,
    );
}

#[sqlx::test]
async fn the_client_rpcs_refuse_a_request_without_a_person(pool: PgPool) {
    let w = world(pool).await;
    let message = "a per-user API token or a session is required for asks";
    refused(
        w.svc
            .list_asks(Request::new(ListAsksRequest::default()))
            .await,
        Code::PermissionDenied,
        message,
    );
    let mut shared = Request::new(GetAskRequest {
        ask_id: "x".to_owned(),
    });
    shared.extensions_mut().insert(Caller {
        user_id: w.alice,
        is_admin: false,
    });
    shared
        .extensions_mut()
        .insert(Credential::SharedClientToken);
    refused(w.svc.get_ask(shared).await, Code::PermissionDenied, message);
}

#[sqlx::test]
async fn the_worker_rpcs_demand_the_owners_box_token(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    let no_token = "a box token is required for asks";

    let message = w.submit_request(None, DECISION);
    refused(
        w.svc.submit_ask(Request::new(message.clone())).await,
        Code::PermissionDenied,
        no_token,
    );
    let poll = PollAskRequest {
        job_id: w.job.clone(),
        attempt: 1,
        r#box: bx(),
        ask_id: ask.ask_id.clone(),
        version: 1,
        wait_s: 0,
    };
    refused(
        w.svc.poll_ask(Request::new(poll.clone())).await,
        Code::PermissionDenied,
        no_token,
    );

    refused(
        w.svc
            .submit_ask(from_box(w.alice, &other_bx(), message.clone()))
            .await,
        Code::PermissionDenied,
        fleet_server::auth::BOX_MISMATCH,
    );
    refused(
        w.svc
            .poll_ask(from_box(w.alice, &other_bx(), poll.clone()))
            .await,
        Code::PermissionDenied,
        fleet_server::auth::BOX_MISMATCH,
    );

    refused(
        w.svc.submit_ask(from_box(w.bob, &bx(), message)).await,
        Code::PermissionDenied,
        fleet_proto::ERR_LEASE_MISMATCH,
    );
    refused(
        w.svc.poll_ask(from_box(w.bob, &bx(), poll)).await,
        Code::PermissionDenied,
        fleet_proto::ERR_LEASE_MISMATCH,
    );
}

#[sqlx::test]
async fn a_plan_needs_its_embedded_decisions_answered_and_carries_them(pool: PgPool) {
    let mut w = world(pool).await;
    let plan = w.submit(PLAN).await.unwrap();
    let shown = w.get(w.alice, &plan.ask_id).await.unwrap();
    assert_eq!(shown.children.len(), 1);
    let child = shown.children[0].ask_id.clone();
    let listed = w
        .svc
        .list_asks(from_user(w.alice, ListAsksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.asks.len(), 1);

    refused(
        w.answer(&plan.ask_id, 1, r#"{"outcome":"approve"}"#).await,
        Code::FailedPrecondition,
        "plan has unanswered decisions",
    );
    refused(
        w.answer(&child, 1, r#"{"outcome":"dismiss"}"#).await,
        Code::InvalidArgument,
        "an embedded decision takes a pick only",
    );
    assert_eq!(
        w.answer(&child, 1, r#"{"outcome":"pick","key":"sqlite"}"#)
            .await
            .unwrap(),
        AskState::Answered
    );
    let none = w.poll(&child, 1, 0).await;
    assert_eq!(none.unwrap_err().code(), Code::PermissionDenied);

    w.answer(
        &plan.ask_id,
        1,
        r#"{"outcome":"steer","text":"go","step_edits":[{"key":"s2","action":"skip"}],"decision_answers":[]}"#,
    )
    .await
    .unwrap();
    w.release().await;
    let delivered = w.poll(&plan.ask_id, 1, 0).await.unwrap();
    assert_eq!(delivered.state(), AskState::Answered);
    let outcome: serde_json::Value =
        serde_json::from_str(delivered.outcome_json.as_deref().unwrap()).unwrap();
    assert_eq!(outcome["outcome"], "steer");
    assert_eq!(outcome["decision_answers"][0]["decision_key"], "d1");
    assert_eq!(outcome["decision_answers"][0]["key"], "sqlite");
    assert_eq!(outcome["step_edits"][0]["key"], "s2");
}

#[sqlx::test]
async fn a_plan_reroll_carries_a_decision_answer_over(pool: PgPool) {
    let mut w = world(pool).await;
    let plan = w.submit(PLAN).await.unwrap();
    let child = w.get(w.alice, &plan.ask_id).await.unwrap().children[0]
        .ask_id
        .clone();
    w.answer(&child, 1, r#"{"outcome":"pick","key":"pg"}"#)
        .await
        .unwrap();
    w.answer(&plan.ask_id, 1, r#"{"outcome":"reroll"}"#)
        .await
        .unwrap();
    w.release().await;
    let next = w.submit_next(&plan.ask_id, PLAN).await.unwrap();
    assert_eq!(next.version, 2);
    let shown = w.get(w.alice, &plan.ask_id).await.unwrap();
    assert_eq!(shown.children.len(), 1);
    assert_ne!(shown.children[0].ask_id, child);
    assert_eq!(shown.children[0].state(), AskState::Answered);
    w.answer(&plan.ask_id, 2, r#"{"outcome":"approve"}"#)
        .await
        .unwrap();
}

#[sqlx::test]
async fn expiry_never_approves_a_plan_and_gives_a_decision_its_default(pool: PgPool) {
    let mut w = world(pool).await;
    let decision = w.submit(DECISION).await.unwrap();
    let plan = w.submit(PLAN).await.unwrap();
    sqlx::query("UPDATE ask SET expires_at = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    let store = Store::new(w.pool.clone());
    assert!(reap_pass(&store).await.unwrap() >= 2);

    let states: Vec<String> = sqlx::query_scalar("SELECT state FROM ask ORDER BY seq")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(states, ["expired", "expired", "expired"]);
    let chosen = w.poll(&decision.ask_id, 1, 0).await.unwrap();
    assert_eq!(chosen.state(), AskState::Expired);
    let outcome: serde_json::Value =
        serde_json::from_str(chosen.outcome_json.as_deref().unwrap()).unwrap();
    assert_eq!(outcome["outcome"], "expired");
    assert_eq!(outcome["default_key"], "pg");
    assert_eq!(
        w.get(w.alice, &decision.ask_id)
            .await
            .unwrap()
            .decided_by
            .as_deref(),
        Some("agent")
    );

    let stopped = w.poll(&plan.ask_id, 1, 0).await.unwrap();
    assert_eq!(stopped.state(), AskState::Expired);
    let outcome = stopped.outcome_json.unwrap();
    assert!(outcome.contains("expired"));
    assert!(!outcome.contains("approve"));
    refused(
        w.answer(&plan.ask_id, 1, r#"{"outcome":"approve"}"#).await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_STALE,
    );
}

#[sqlx::test]
async fn a_due_ask_expires_on_the_poll_without_the_sweep(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    sqlx::query("UPDATE ask SET expires_at = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    let polled = w.poll(&ask.ask_id, 1, 25).await.unwrap();
    assert_eq!(polled.state(), AskState::Expired);
}

#[sqlx::test]
async fn an_ask_of_a_lost_job_is_cancelled(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    sqlx::query("UPDATE jobs SET state = 'LOST'")
        .execute(&w.pool)
        .await
        .unwrap();
    let store = Store::new(w.pool.clone());
    assert!(reap_pass(&store).await.unwrap() >= 1);
    let shown = w.get(w.alice, &ask.ask_id).await.unwrap();
    assert_eq!(shown.ask.unwrap().state(), AskState::Cancelled);
    refused(
        w.answer(&ask.ask_id, 1, r#"{"outcome":"dismiss"}"#).await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_STALE,
    );
    refused(
        w.submit(DECISION).await,
        Code::PermissionDenied,
        fleet_proto::ERR_LEASE_MISMATCH,
    );
}

#[sqlx::test]
async fn a_refused_spec_never_echoes_job_text(pool: PgPool) {
    let mut w = world(pool).await;
    let marker = "ZZ-secret-marker";
    let bad_key = format!(
        r#"{{"kind":"decision","key":"{marker}","question":"q","options":[{{"key":"a","label":"A"}},{{"key":"b","label":"B"}}]}}"#
    );
    let status = w.submit(&bad_key).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(!status.message().contains(marker), "{}", status.message());
    let unknown = format!(r#"{{"kind":"decision","{marker}":1}}"#);
    let status = w.submit(&unknown).await.unwrap_err();
    assert!(!status.message().contains(marker), "{}", status.message());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ask")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[sqlx::test]
async fn the_image_rpc_and_image_references_are_refused_while_images_are_off(pool: PgPool) {
    let mut w = world(pool).await;
    refused(
        w.svc
            .get_ask_image(from_user(
                w.alice,
                GetAskImageRequest {
                    ask_id: "x".to_owned(),
                    version: 1,
                    hash: "0".repeat(64),
                },
            ))
            .await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_IMAGES_DISABLED,
    );
    let with_image = format!(
        r#"{{"kind":"decision","key":"d1","question":"q","options":[{{"key":"a","label":"A","image":{{"hash":"{}","alt":"a chart"}}}},{{"key":"b","label":"B"}}]}}"#,
        "a".repeat(64)
    );
    assert_eq!(
        w.submit(&with_image).await.unwrap_err().code(),
        Code::InvalidArgument
    );
}

#[sqlx::test]
async fn a_next_version_cannot_overwrite_a_held_reroll(pool: PgPool) {
    let mut w = world(pool).await;
    let ask = w.submit(DECISION).await.unwrap();
    w.answer(&ask.ask_id, 1, r#"{"outcome":"reroll"}"#)
        .await
        .unwrap();
    refused(
        w.submit_next(&ask.ask_id, DECISION).await,
        Code::FailedPrecondition,
        fleet_proto::ERR_ASK_STALE,
    );
    Asks::new(w.pool.clone())
        .revoke(w.alice, &ask.ask_id, 1)
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_reroll_inside_the_submit_interval_is_accepted(pool: PgPool) {
    let mut w = world(pool).await;
    let first = w.submit_request(None, DECISION);
    let ask = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), first))
        .await
        .unwrap()
        .into_inner();
    w.answer(&ask.ask_id, 1, r#"{"outcome":"reroll"}"#)
        .await
        .unwrap();
    w.release().await;
    let next = w.submit_request(Some(&ask.ask_id), DECISION);
    let reply = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), next))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.version, 2);
}

#[sqlx::test]
async fn a_key_from_an_earlier_attempt_is_not_replayed(pool: PgPool) {
    let mut w = world(pool).await;
    let message = w.submit_request(None, DECISION);
    let first = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), message.clone()))
        .await
        .unwrap()
        .into_inner();
    sqlx::query("UPDATE jobs SET attempt = 2")
        .execute(&w.pool)
        .await
        .unwrap();
    w.relax().await;
    let retry = SubmitAskRequest {
        attempt: 2,
        ..message
    };
    let second = w
        .svc
        .submit_ask(from_box(w.alice, &bx(), retry))
        .await
        .map(tonic::Response::into_inner);
    assert_ne!(second.map(|r| r.ask_id).ok(), Some(first.ask_id));
}
