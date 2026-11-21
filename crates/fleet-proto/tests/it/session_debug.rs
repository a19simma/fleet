//! Replies that carry a session CSRF token, an API token, a Box token or a device code never
//! print that value under Debug.

use fleet_proto::v1::{
    CreateApiTokenReply, CreateDeviceCodeReply, ExchangeCliLoginReply, ExchangeCliLoginRequest,
    GetSessionReply, IssueBoxTokenReply, PollCliLoginReply, PollCliLoginRequest,
    StartCliLoginReply,
};

const SECRET: &str = "zq-secret-0123456789abcdef";

fn printed(message: &impl std::fmt::Debug) -> [String; 2] {
    [format!("{message:?}"), format!("{message:#?}")]
}

#[test]
fn get_session_reply_debug_hides_the_csrf_token() {
    let reply = GetSessionReply {
        user_id: 7,
        username: "alice".into(),
        is_admin: true,
        csrf: SECRET.into(),
    };
    for text in printed(&reply) {
        assert!(!text.contains(SECRET), "{text}");
        assert!(text.contains("GetSessionReply"), "{text}");
        assert!(text.contains("alice"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
}

#[test]
fn token_and_code_replies_debug_hide_the_value() {
    let texts = [
        printed(&CreateApiTokenReply {
            id: 3,
            token: SECRET.into(),
        }),
        printed(&IssueBoxTokenReply {
            id: 3,
            token: SECRET.into(),
            ..IssueBoxTokenReply::default()
        }),
        printed(&CreateDeviceCodeReply {
            code: SECRET.into(),
            expires_in_minutes: 10,
        }),
        printed(&StartCliLoginReply {
            handle: SECRET.into(),
            sign_in_code: SECRET.into(),
            poll_secret: SECRET.into(),
            ..StartCliLoginReply::default()
        }),
        printed(&PollCliLoginRequest {
            poll_secret: SECRET.into(),
        }),
        printed(&PollCliLoginReply {
            token: SECRET.into(),
            ..PollCliLoginReply::default()
        }),
        printed(&ExchangeCliLoginRequest {
            auth_code: SECRET.into(),
            code_verifier: SECRET.into(),
        }),
        printed(&ExchangeCliLoginReply {
            token: SECRET.into(),
            ..ExchangeCliLoginReply::default()
        }),
    ];
    for text in texts.iter().flatten() {
        assert!(!text.contains(SECRET), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
}
