//! The browser-session arm of `BearerAuth` (ADR-0072): `x-fleet-session` resolves to the same
//! `Caller` an API token does, `x-fleet-csrf` guards every non-read RPC, and each refusal carries
//! one fixed reason. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use fleet_server::auth::{
    ADMIN_REQUIRED, BearerAuth, CSRF_INVALID, CSRF_REQUIRED, Metadata, Presented,
    SESSION_AND_BEARER, SESSION_INVALID, SESSION_NOT_FOR_SERVICE, SESSION_NOT_ON_LISTENER,
    SESSION_REQUIRED,
};
use fleet_server::config::Token;
use fleet_server::cred::users::Users;
use sqlx::PgPool;
use tonic::{Code, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const COOKIE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CSRF: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const READ: &str = "/fleet.v1.FleetJobs/ListJobs";
const WRITE: &str = "/fleet.v1.FleetJobs/CancelJob";
const GET_SESSION: &str = "/fleet.v1.FleetSession/GetSession";
const END_SESSION: &str = "/fleet.v1.FleetSession/EndSession";

fn auth(pool: &PgPool) -> BearerAuth {
    public(pool).with_session_arm()
}

fn public(pool: &PgPool) -> BearerAuth {
    let box_token = Token::new(BOX.into()).unwrap();
    let client = Token::new(CLIENT.into()).unwrap();
    BearerAuth::new(&box_token, Some(&client)).with_users(Users::new(pool.clone()))
}

async fn user(pool: &PgPool, name: &str, admin: bool) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username, is_admin) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(admin)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn session(pool: &PgPool, user_id: i64, cookie: &str, expires_in: &str, idle_for: &str) {
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at, last_seen) \
         VALUES (sha256($1::bytea), $2, $3, now() + $4::interval, now() - $5::interval)",
    )
    .bind(cookie.as_bytes())
    .bind(user_id)
    .bind(CSRF)
    .bind(expires_in)
    .bind(idle_for)
    .execute(pool)
    .await
    .unwrap();
}

async fn live(pool: &PgPool, admin: bool) -> i64 {
    let id = user(pool, "alice", admin).await;
    session(pool, id, COOKIE, "1 hour", "0 seconds").await;
    id
}

fn with_session<'a>(cookie: &'a [u8], csrf: Option<&'a [u8]>) -> Presented<'a> {
    Presented {
        authorization: None,
        session: Metadata::One(cookie),
        csrf: csrf.map_or(Metadata::Absent, Metadata::One),
    }
}

fn refused(result: Result<impl std::fmt::Debug, Status>, code: Code, reason: &str) {
    let status = result.expect_err("the request passed");
    assert_eq!(status.code(), code, "{status:?}");
    assert_eq!(status.message(), reason);
}

#[sqlx::test]
async fn a_live_session_resolves_its_user(pool: PgPool) {
    let id = live(&pool, false).await;
    let done = auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    let caller = done.resolved.caller.unwrap();
    assert_eq!(caller.user_id, id);
    assert!(!caller.is_admin);
    assert!(done.resolved.box_caller.is_none());
    let session = done.session.unwrap();
    assert_eq!(session.username(), "alice");
    assert_eq!(session.csrf(), CSRF.as_bytes());
}

#[sqlx::test]
async fn an_expired_session_is_refused(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "-1 second", "0 seconds").await;
    let result = auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

#[sqlx::test]
async fn an_idle_session_is_refused(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "31 minutes").await;
    let result = auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

#[sqlx::test]
async fn a_session_used_within_the_idle_window_passes(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "29 minutes").await;
    auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_revoked_session_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    auth.resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    Users::new(pool.clone())
        .end_session(COOKIE.as_bytes())
        .await
        .unwrap();
    let result = auth
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

async fn waiting_on_a_lock(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        > 0
}

#[sqlx::test]
async fn a_logout_racing_the_lookup_refuses_the_request(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "120 seconds").await;
    let mut logout = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM web_sessions WHERE id_hash = sha256($1::bytea)")
        .bind(COOKIE.as_bytes())
        .execute(&mut *logout)
        .await
        .unwrap();
    let auth = auth(&pool);
    let request = tokio::spawn(async move {
        auth.resolve_request(
            WRITE,
            &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
        )
        .await
        .map(|done| done.resolved.caller)
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !request.is_finished() && !waiting_on_a_lock(&pool).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the request never reached the session row"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    logout.commit().await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), request)
        .await
        .unwrap()
        .unwrap();
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

#[sqlx::test]
async fn an_unknown_session_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let other = "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let result = auth(&pool)
        .resolve_request(READ, &with_session(other.as_bytes(), None))
        .await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

#[sqlx::test]
async fn a_write_without_csrf_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let result = auth(&pool)
        .resolve_request(WRITE, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::PermissionDenied, CSRF_REQUIRED);
}

#[sqlx::test]
async fn a_write_with_a_wrong_csrf_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let wrong = CSRF.replace('f', "e");
    let result = auth(&pool)
        .resolve_request(
            WRITE,
            &with_session(COOKIE.as_bytes(), Some(wrong.as_bytes())),
        )
        .await;
    refused(result, Code::PermissionDenied, CSRF_INVALID);
}

#[sqlx::test]
async fn a_write_with_a_repeated_csrf_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let presented = Presented {
        authorization: None,
        session: Metadata::One(COOKIE.as_bytes()),
        csrf: Metadata::Repeated,
    };
    let result = auth(&pool).resolve_request(WRITE, &presented).await;
    refused(result, Code::PermissionDenied, CSRF_INVALID);
}

#[sqlx::test]
async fn a_write_with_the_right_csrf_passes(pool: PgPool) {
    live(&pool, false).await;
    auth(&pool)
        .resolve_request(
            WRITE,
            &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
        )
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_read_without_csrf_passes(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for path in [
        READ,
        GET_SESSION,
        "/fleet.v1.FleetJobs/GetJob",
        "/fleet.v1.FleetJobs/ReadTranscript",
        "/fleet.v1.FleetJobs/StreamShellLog",
        "/fleet.v1.FleetWork/ExportWork",
        "/fleet.v1.FleetBoxes/ListBoxesPage",
        "/fleet.v1.FleetAccount/ListPasskeys",
        "/fleet.v1.FleetCredentialPools/ListCredentialPools",
    ] {
        auth.resolve_request(path, &with_session(COOKIE.as_bytes(), None))
            .await
            .unwrap_or_else(|status| panic!("{path}: {status:?}"));
    }
}

#[sqlx::test]
async fn every_write_shape_needs_csrf(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for path in [
        END_SESSION,
        "/fleet.v1.FleetJobs/SubmitJob",
        "/fleet.v1.FleetWork/NextWork",
        "/fleet.v1.FleetWork/ImportWork",
        "/fleet.v1.FleetEdit/DecideEdit",
        "/fleet.v1.FleetAccount/CreateApiToken",
        "/fleet.v1.FleetAccount/DeletePasskey",
        "/fleet.v1.FleetAccount/CreateDeviceCode",
        "/fleet.v1.FleetEnvironments/PutEnvironmentSecret",
        "/fleet.v1.FleetBoxTokens/IssueBoxToken",
        "/fleet.v1.FleetCredentialPools/EnableCredential",
    ] {
        let result = auth
            .resolve_request(path, &with_session(COOKIE.as_bytes(), None))
            .await;
        refused(result, Code::PermissionDenied, CSRF_REQUIRED);
    }
}

#[sqlx::test]
async fn ingest_and_worker_refuse_a_session(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for path in [
        "/fleet.v1.FleetIngest/PushEvents",
        "/fleet.v1.FleetIngest/Heartbeat",
        "/fleet.v1.FleetWorker/ClaimJob",
        "/fleet.v1.FleetWorker/GetJobCredentials",
        "/fleet.v1.FleetUnknown/Anything",
    ] {
        let result = auth
            .resolve_request(
                path,
                &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
            )
            .await;
        refused(result, Code::PermissionDenied, SESSION_NOT_FOR_SERVICE);
    }
}

#[sqlx::test]
async fn a_session_is_never_a_box_caller(pool: PgPool) {
    live(&pool, false).await;
    let done = auth(&pool)
        .resolve_request(
            "/fleet.v1.FleetBoxTokens/ListBoxTokens",
            &with_session(COOKIE.as_bytes(), None),
        )
        .await
        .unwrap();
    assert!(done.resolved.box_caller.is_none());
    assert!(done.resolved.caller.is_some());
}

#[sqlx::test]
async fn a_session_with_authorization_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    let header = format!("Bearer {CLIENT}");
    for session in [
        Metadata::One(COOKIE.as_bytes()),
        Metadata::One(b"".as_slice()),
        Metadata::Repeated,
    ] {
        let presented = Presented {
            authorization: Some(header.as_bytes()),
            session,
            csrf: Metadata::One(CSRF.as_bytes()),
        };
        let result = auth.resolve_request(READ, &presented).await;
        refused(result, Code::Unauthenticated, SESSION_AND_BEARER);
    }
}

#[sqlx::test]
async fn a_repeated_session_header_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let presented = Presented {
        authorization: None,
        session: Metadata::Repeated,
        csrf: Metadata::Absent,
    };
    let result = auth(&pool).resolve_request(READ, &presented).await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

fn hostile(base: &str) -> Vec<Vec<u8>> {
    let mut upper = base.to_owned();
    upper.make_ascii_uppercase();
    let mut cases = vec![
        Vec::new(),
        b" ".to_vec(),
        format!("{base}\r").into_bytes(),
        format!("{base}\r\n").into_bytes(),
        format!("{base}\n").into_bytes(),
        format!("{base}\u{85}").into_bytes(),
        format!("{base}\u{2028}").into_bytes(),
        format!(" {base}").into_bytes(),
        format!("{base} ").into_bytes(),
        format!("{base}\t").into_bytes(),
        format!("{base}\0").into_bytes(),
        format!("{base}0").into_bytes(),
        base.as_bytes()[1..].to_vec(),
        base.repeat(64).into_bytes(),
        format!("{}\u{e9}", &base[..62]).into_bytes(),
        format!("{}\u{ff10}", &base[..61]).into_bytes(),
        b"\xff\xfe".to_vec(),
        upper.into_bytes(),
        format!("Bearer {base}").into_bytes(),
        format!("{base},{base}").into_bytes(),
    ];
    let mut mixed = base.as_bytes().to_vec();
    if let Some(letter) = mixed.iter_mut().find(|b| b.is_ascii_lowercase()) {
        letter.make_ascii_uppercase();
    }
    cases.push(mixed);
    cases
}

#[sqlx::test]
async fn hostile_session_values_are_refused(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for case in hostile(COOKIE) {
        let result = auth
            .resolve_request(READ, &with_session(&case, Some(CSRF.as_bytes())))
            .await;
        let status = result.expect_err(&format!("{case:?} passed"));
        assert_eq!(status.code(), Code::Unauthenticated, "{case:?}");
        assert_eq!(status.message(), SESSION_INVALID, "{case:?}");
    }
}

#[sqlx::test]
async fn hostile_csrf_values_are_refused_on_a_write(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for case in hostile(CSRF) {
        let result = auth
            .resolve_request(WRITE, &with_session(COOKIE.as_bytes(), Some(&case)))
            .await;
        let status = result.expect_err(&format!("{case:?} passed"));
        assert_eq!(status.code(), Code::PermissionDenied, "{case:?}");
        assert_eq!(status.message(), CSRF_INVALID, "{case:?}");
    }
}

#[sqlx::test]
async fn no_refusal_echoes_the_presented_value(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    let marker = "zq-marker-0123456789abcdef0123456789abcdef0123456789abcdef012345";
    for (path, presented) in [
        (READ, with_session(marker.as_bytes(), None)),
        (
            WRITE,
            with_session(COOKIE.as_bytes(), Some(marker.as_bytes())),
        ),
    ] {
        let status = auth.resolve_request(path, &presented).await.unwrap_err();
        assert!(!status.message().contains("zq-marker"), "{status:?}");
    }
}

#[sqlx::test]
async fn an_admin_session_reaches_admin_rpcs_and_a_demotion_bites(pool: PgPool) {
    let id = live(&pool, true).await;
    let auth = auth(&pool);
    let path = "/fleet.v1.FleetCapabilityAdmin/ListCapabilities";
    let done = auth
        .resolve_request(path, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    assert!(done.resolved.caller.unwrap().is_admin);
    sqlx::query("UPDATE users SET is_admin = false WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let result = auth
        .resolve_request(path, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::PermissionDenied, ADMIN_REQUIRED);
}

#[sqlx::test]
async fn a_non_admin_session_is_refused_on_admin_rpcs(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for path in [
        "/fleet.v1.FleetCapabilityAdmin/GrantCapability",
        "/fleet.v1.FleetLayers/SetPlatformLayer",
        "/fleet.v1.FleetHosts/RemoveHost",
        "/fleet.v1.FleetCapabilityAdmin/Unknown",
    ] {
        let result = auth
            .resolve_request(
                path,
                &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
            )
            .await;
        refused(result, Code::PermissionDenied, ADMIN_REQUIRED);
    }
}

#[sqlx::test]
async fn person_only_rpcs_accept_a_session(pool: PgPool) {
    live(&pool, false).await;
    let auth = auth(&pool);
    for path in [
        "/fleet.v1.FleetEdit/DecideEdit",
        "/fleet.v1.FleetWork/ImportWork",
        "/fleet.v1.FleetEnvironments/CreateEnvironment",
        "/fleet.v1.FleetBoxTokens/IssueBoxToken",
        "/fleet.v1.FleetJobs/GetJobPins",
        "/fleet.v1.FleetLayers/GetPlatformLayer",
        "/fleet.v1.FleetAccount/CreateDeviceCode",
        END_SESSION,
    ] {
        auth.resolve_request(
            path,
            &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
        )
        .await
        .unwrap_or_else(|status| panic!("{path}: {status:?}"));
    }
}

#[sqlx::test]
async fn bearer_tokens_never_reach_the_session_service(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    let token = Users::new(pool.clone())
        .create_api_token(id, "t")
        .await
        .unwrap();
    let api = format!("Bearer {}", String::from_utf8_lossy(token.token.expose()));
    let client = format!("Bearer {CLIENT}");
    let auth = auth(&pool);
    for header in [&api, &client] {
        for path in [
            GET_SESSION,
            END_SESSION,
            "/fleet.v1.FleetAccount/CreateDeviceCode",
            "/fleet.v1.FleetAccount/CreateApiToken",
            "/fleet.v1.FleetAccount/RevokeApiToken",
            "/fleet.v1.FleetAccount/DeletePasskey",
        ] {
            let presented = Presented {
                authorization: Some(header.as_bytes()),
                session: Metadata::Absent,
                csrf: Metadata::Absent,
            };
            let result = auth.resolve_request(path, &presented).await;
            refused(result, Code::PermissionDenied, SESSION_REQUIRED);
        }
    }
}

#[sqlx::test]
async fn the_account_service_refuses_tokens_that_name_no_person(pool: PgPool) {
    let auth = auth(&pool);
    let client = format!("Bearer {CLIENT}");
    let presented = Presented {
        authorization: Some(client.as_bytes()),
        session: Metadata::Absent,
        csrf: Metadata::Absent,
    };
    let result = auth
        .resolve_request("/fleet.v1.FleetAccount/ListApiTokens", &presented)
        .await;
    refused(
        result,
        Code::PermissionDenied,
        fleet_server::auth::ACCOUNT_NEEDS_USER,
    );
    let boxed = format!("Bearer {BOX}");
    let presented = Presented {
        authorization: Some(boxed.as_bytes()),
        session: Metadata::Absent,
        csrf: Metadata::Absent,
    };
    let result = auth
        .resolve_request("/fleet.v1.FleetAccount/ListApiTokens", &presented)
        .await;
    assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
}

#[sqlx::test]
async fn no_header_at_all_is_unauthenticated(pool: PgPool) {
    let presented = Presented {
        authorization: None,
        session: Metadata::Absent,
        csrf: Metadata::One(CSRF.as_bytes()),
    };
    let result = auth(&pool).resolve_request(READ, &presented).await;
    refused(
        result,
        Code::Unauthenticated,
        "missing or invalid bearer token",
    );
}

#[sqlx::test]
async fn a_session_without_a_user_store_is_refused(pool: PgPool) {
    live(&pool, false).await;
    let box_token = Token::new(BOX.into()).unwrap();
    let bare = BearerAuth::new(&box_token, None).with_session_arm();
    let result = bare
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await;
    refused(result, Code::Unauthenticated, SESSION_INVALID);
}

#[sqlx::test]
async fn a_stored_session_with_a_malformed_value_is_still_refused(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    let upper = COOKIE.to_ascii_uppercase();
    let long = format!("{COOKIE}0");
    let short = &COOKIE[1..];
    let auth = auth(&pool);
    for value in [upper.as_str(), long.as_str(), short] {
        session(&pool, id, value, "1 hour", "0 seconds").await;
        let result = auth
            .resolve_request(READ, &with_session(value.as_bytes(), None))
            .await;
        refused(result, Code::Unauthenticated, SESSION_INVALID);
    }
}

#[sqlx::test]
async fn the_public_listener_refuses_every_session_shape(pool: PgPool) {
    live(&pool, false).await;
    let public = public(&pool);
    let header = format!("Bearer {CLIENT}");
    for (path, presented) in [
        (READ, with_session(COOKIE.as_bytes(), None)),
        (
            WRITE,
            with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
        ),
        (GET_SESSION, with_session(COOKIE.as_bytes(), None)),
        (
            READ,
            Presented {
                authorization: None,
                session: Metadata::Repeated,
                csrf: Metadata::Absent,
            },
        ),
        (
            READ,
            Presented {
                authorization: Some(header.as_bytes()),
                session: Metadata::One(COOKIE.as_bytes()),
                csrf: Metadata::Absent,
            },
        ),
    ] {
        let result = public.resolve_request(path, &presented).await;
        refused(result, Code::PermissionDenied, SESSION_NOT_ON_LISTENER);
    }
    let bearer = Presented {
        authorization: Some(header.as_bytes()),
        session: Metadata::Absent,
        csrf: Metadata::Absent,
    };
    public.resolve_request(READ, &bearer).await.unwrap();
}

#[sqlx::test]
async fn an_api_token_keeps_the_account_list_rpcs(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    let token = Users::new(pool.clone())
        .create_api_token(id, "t")
        .await
        .unwrap();
    let api = format!("Bearer {}", String::from_utf8_lossy(token.token.expose()));
    let presented = Presented {
        authorization: Some(api.as_bytes()),
        session: Metadata::Absent,
        csrf: Metadata::Absent,
    };
    for path in [
        "/fleet.v1.FleetAccount/ListApiTokens",
        "/fleet.v1.FleetAccount/ListPasskeys",
    ] {
        let done = public(&pool)
            .resolve_request(path, &presented)
            .await
            .unwrap();
        assert_eq!(done.resolved.caller.unwrap().user_id, id, "{path}");
    }
}

async fn idle_secs(pool: &PgPool) -> f64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - last_seen)::float8 FROM web_sessions \
         WHERE id_hash = sha256($1::bytea)",
    )
    .bind(COOKIE.as_bytes())
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_refused_request_does_not_extend_the_idle_window(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "5 minutes").await;
    let auth = auth(&pool);
    let wrong = CSRF.replace('f', "e");
    for (path, csrf) in [
        (WRITE, None),
        (WRITE, Some(wrong.as_bytes())),
        (
            "/fleet.v1.FleetCapabilityAdmin/ListCapabilities",
            Some(CSRF.as_bytes()),
        ),
    ] {
        auth.resolve_request(path, &with_session(COOKIE.as_bytes(), csrf))
            .await
            .unwrap_err();
        assert!(idle_secs(&pool).await > 240.0, "{path} moved the window");
    }
    auth.resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    assert!(
        idle_secs(&pool).await < 30.0,
        "a pass did not move the window"
    );
}

#[sqlx::test]
async fn a_session_seen_within_a_minute_is_not_rewritten(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "40 seconds").await;
    auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    assert!(
        idle_secs(&pool).await > 35.0,
        "a fresh session was rewritten"
    );
}

#[sqlx::test]
async fn a_session_seen_over_a_minute_ago_is_rewritten(pool: PgPool) {
    let id = user(&pool, "alice", false).await;
    session(&pool, id, COOKIE, "1 hour", "70 seconds").await;
    auth(&pool)
        .resolve_request(READ, &with_session(COOKIE.as_bytes(), None))
        .await
        .unwrap();
    assert!(
        idle_secs(&pool).await < 30.0,
        "a stale session was not rewritten"
    );
}

#[sqlx::test]
async fn enable_credential_with_the_right_csrf_passes(pool: PgPool) {
    let id = live(&pool, false).await;
    let done = auth(&pool)
        .resolve_request(
            "/fleet.v1.FleetCredentialPools/EnableCredential",
            &with_session(COOKIE.as_bytes(), Some(CSRF.as_bytes())),
        )
        .await
        .unwrap();
    assert_eq!(done.resolved.caller.unwrap().user_id, id);
}
