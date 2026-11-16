//! Credential interceptor against the fake `fleet.v1` upstream: which headers each class sends.
//!
//! Every class sends the client token in `x-fleet-client`; the token is read per call.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use fake::{Call, Fake};
use s4_prerender_stream::{
    CallCredentials, ClientToken, Credentials, Csrf, SessionId,
    fleet::v1::{EndSessionRequest, GetSessionRequest, fleet_session_client::FleetSessionClient},
};
use tokio::time::timeout;
use tonic::transport::Channel;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(5);
const SESSION: &str = "sess-SECRET-0123456789abcdef";
const CSRF: &str = "csrf-SECRET-fedcba9876543210";
const CLIENT: &str = "client-SECRET-0123456789";

async fn one_call(
    credentials: Credentials,
    mutate: bool,
) -> Result<Call, Box<dyn std::error::Error + Send + Sync>> {
    let fake = Fake::start().await?;
    let channel = Channel::from_shared(fake.uri())?.connect().await?;
    let mut client = FleetSessionClient::with_interceptor(
        channel,
        CallCredentials::new(ClientToken::fixed(CLIENT)?, credentials),
    );
    if mutate {
        timeout(WAIT, client.end_session(EndSessionRequest {})).await??;
    } else {
        timeout(WAIT, client.get_session(GetSessionRequest {})).await??;
    }
    let mut calls = fake.calls();
    assert_eq!(calls.len(), 1);
    calls.pop().ok_or_else(|| "no call recorded".into())
}

struct Case {
    name: &'static str,
    credentials: Credentials,
    mutate: bool,
    want_session: &'static [&'static str],
    want_csrf: &'static [&'static str],
}

#[tokio::test]
async fn each_class_sends_exactly_its_headers() -> TestResult {
    let session = SessionId::new(SESSION)?;
    let csrf = Csrf::new(CSRF)?;
    let table = [
        Case {
            name: "anonymous",
            credentials: Credentials::Anonymous,
            mutate: false,
            want_session: &[],
            want_csrf: &[],
        },
        Case {
            name: "read",
            credentials: Credentials::Read(session.clone()),
            mutate: false,
            want_session: &[SESSION],
            want_csrf: &[],
        },
        Case {
            name: "mutation",
            credentials: Credentials::Mutation(session, csrf),
            mutate: true,
            want_session: &[SESSION],
            want_csrf: &[CSRF],
        },
    ];
    for Case {
        name,
        credentials,
        mutate,
        want_session,
        want_csrf,
    } in table
    {
        let call = one_call(credentials, mutate).await?;
        assert!(call.client == [CLIENT], "{name} client header differs");
        assert_eq!(call.session, want_session, "{name} session");
        assert_eq!(call.csrf, want_csrf, "{name} csrf");
    }
    Ok(())
}

#[test]
fn debug_output_redacts_session_and_csrf() -> TestResult {
    let all = [
        Credentials::Anonymous,
        Credentials::Read(SessionId::new(SESSION)?),
        Credentials::Mutation(SessionId::new(SESSION)?, Csrf::new(CSRF)?),
    ];
    for credentials in all {
        for out in [format!("{credentials:?}"), format!("{credentials:#?}")] {
            assert!(!out.contains("SECRET"), "{out}");
        }
    }
    let read = format!("{:?}", Credentials::Read(SessionId::new(SESSION)?));
    assert!(read.contains("Read") && read.contains("redacted"), "{read}");
    Ok(())
}

#[tokio::test]
async fn debug_output_redacts_the_client_token() -> TestResult {
    let token = ClientToken::fixed(CLIENT)?;
    let call = CallCredentials::new(token.clone(), Credentials::Anonymous);
    let upstream = s4_prerender_stream::Upstream::lazy("http://127.0.0.1:1", token.clone())?;
    for out in [
        format!("{token:?}"),
        format!("{call:#?}"),
        format!("{upstream:?}"),
    ] {
        assert!(
            !out.contains("SECRET"),
            "debug output leaks the client token"
        );
        assert!(
            out.contains("redacted"),
            "debug output lacks the redaction mark"
        );
    }
    Ok(())
}
