//! The browser-session arm of [`BearerAuth`] (ADR-0072).
//!
//! The web UI server forwards the session cookie value in [`SESSION_HEADER`] and, on every RPC
//! outside [`READ_RPCS`], the session's CSRF token in [`CSRF_HEADER`]. Only the internal listener,
//! built with [`BearerAuth::with_session_arm`], reads them; the public listener refuses any
//! request that carries [`SESSION_HEADER`] with [`SESSION_NOT_ON_LISTENER`].
//!
//! The arm reads `web_sessions` and `users` with the idle and absolute expiry and yields the same
//! [`Caller`] an API token does, with `is_admin` read in that lookup. It reaches the client scope,
//! the session-only RPCs and, for an admin, the admin RPCs. It never reaches `FleetIngest` or
//! `FleetWorker` and is never a [`super::BoxCaller`]. The idle window moves only after every
//! check passed, and at most once a minute. A request that carries both a session and
//! `authorization` is refused. The auth layer logs only the peer address and status code, and
//! every refusal carries a fixed reason, so neither header value reaches a log line or a client.

use fleet_core::constant_time_eq;
use tonic::Status;
use tonic::codegen::http::Request;

use super::{
    ADMIN_REQUIRED, BearerAuth, Caller, Credential, Requirement, Resolved, admin_allowed,
    requirement,
};
use crate::config::Secret;
use crate::cred::users::SessionOwner;

/// The gRPC metadata key that carries the session cookie value.
pub const SESSION_HEADER: &str = "x-fleet-session";

/// The gRPC metadata key that carries the session's CSRF token.
pub const CSRF_HEADER: &str = "x-fleet-csrf";

/// Length in bytes of a session cookie value: 32 random bytes as lowercase hex.
pub const SESSION_VALUE_LEN: usize = 64;

/// The fixed `UNAUTHENTICATED` reason for a missing, malformed, unknown, idle, expired or
/// revoked session.
pub const SESSION_INVALID: &str = "missing or invalid session";

/// The fixed `UNAUTHENTICATED` reason when a request carries a session and `authorization`.
pub const SESSION_AND_BEARER: &str = "send a session or a bearer token, not both";

/// The fixed `PERMISSION_DENIED` reason when a session asks for a service it never reaches.
pub const SESSION_NOT_FOR_SERVICE: &str = "a session is not valid for this service";

/// The fixed `PERMISSION_DENIED` reason when the public listener sees a session header.
pub const SESSION_NOT_ON_LISTENER: &str = "a session is not valid on this listener";

/// The fixed `PERMISSION_DENIED` reason when a non-read RPC carries no CSRF token.
pub const CSRF_REQUIRED: &str = "csrf token required";

/// The fixed `PERMISSION_DENIED` reason when the CSRF token does not match the session's.
pub const CSRF_INVALID: &str = "csrf token invalid";

/// Every RPC a session reaches that changes nothing.
///
/// Any other path needs a CSRF token on the session arm. A unit test parses `fleet.proto`, `ask.proto`, `own_box.proto` and `push.proto` and
/// requires every non-box RPC in exactly one of this list and [`WRITE_RPCS`].
pub const READ_RPCS: [&str; 59] = [
    "/fleet.v1.FleetQuery/ListFleet",
    "/fleet.v1.FleetJobs/GetJob",
    "/fleet.v1.FleetJobs/ListJobsPage",
    "/fleet.v1.FleetJobs/ListJobs",
    "/fleet.v1.FleetJobs/ReadTranscript",
    "/fleet.v1.FleetJobs/ReadJobEvents",
    "/fleet.v1.FleetJobs/GetStats",
    "/fleet.v1.FleetJobs/GetJobTiming",
    "/fleet.v1.FleetJobs/StreamShellLog",
    "/fleet.v1.FleetProfiles/GetProfile",
    "/fleet.v1.FleetProfiles/ListProfiles",
    "/fleet.v1.FleetJobs/GetJobPins",
    "/fleet.v1.FleetProfiles/ListInlineContent",
    "/fleet.v1.FleetLayers/GetPlatformLayer",
    "/fleet.v1.FleetLayers/ListPlatformLayerVersions",
    "/fleet.v1.FleetLayers/GetBoxLayer",
    "/fleet.v1.FleetCapabilityAdmin/ListCapabilities",
    "/fleet.v1.FleetBatches/GetBatch",
    "/fleet.v1.FleetCredentials/ListCredentials",
    "/fleet.v1.FleetRepos/ListRepos",
    "/fleet.v1.FleetHosts/ListHosts",
    "/fleet.v1.FleetHosts/ListHostRequests",
    "/fleet.v1.FleetSession/GetSession",
    "/fleet.v1.FleetIdentity/WhoAmI",
    "/fleet.v1.FleetBoxes/ListBoxesPage",
    "/fleet.v1.FleetManagedBoxes/ListManagedBoxes",
    "/fleet.v1.FleetAccount/ListApiTokens",
    "/fleet.v1.FleetAccount/ListPasskeys",
    "/fleet.v1.FleetBoxTokens/ListBoxTokens",
    "/fleet.v1.FleetWork/ListWorkProjects",
    "/fleet.v1.FleetWork/ListWorkItems",
    "/fleet.v1.FleetWork/GetWorkItem",
    "/fleet.v1.FleetWork/ListWorkDefers",
    "/fleet.v1.FleetWork/ExportWork",
    "/fleet.v1.FleetRetro/ListRetros",
    "/fleet.v1.FleetRetro/ListImprovements",
    "/fleet.v1.FleetRetro/ListPitfalls",
    "/fleet.v1.FleetRetro/GetWorkBrief",
    "/fleet.v1.FleetEdit/ListEdits",
    "/fleet.v1.FleetEdit/GetEdit",
    "/fleet.v1.FleetEnvironments/ListEnvironments",
    "/fleet.v1.FleetEnvironments/GetEnvironment",
    "/fleet.v1.FleetEnvironments/GetEnvironmentVersion",
    "/fleet.v1.FleetEnvironments/ListEnvironmentVersions",
    "/fleet.v1.FleetEnvironments/GetEnvironmentDefault",
    "/fleet.v1.FleetMyBox/GetMyBox",
    "/fleet.v1.FleetMyBox/ListMyBoxes",
    "/fleet.v1.FleetLogins/ListLogins",
    "/fleet.v1.FleetLogins/ListLoginFanout",
    "/fleet.v1.FleetLogins/PlanLoginRemoval",
    "/fleet.v1.FleetBoxFacts/GetBoxFacts",
    "/fleet.v1.FleetBoxLogs/GetBoxLogs",
    "/fleet.v1.FleetBoxShell/ListShellTargets",
    "/fleet.v1.FleetBoxBackups/ListBoxBackups",
    "/fleet.v1.FleetAsks/ListAsks",
    "/fleet.v1.FleetAsks/GetAsk",
    "/fleet.v1.FleetAsks/GetAskImage",
    "/fleet.v1.FleetOwnBox/ListOwnBoxes",
    "/fleet.v1.FleetPush/ListMyDevices",
];

/// Every RPC a session reaches that changes state. It needs a CSRF token on the session arm.
/// The list exists so the classification test can tell a new RPC from a classified one.
pub const WRITE_RPCS: [&str; 78] = [
    "/fleet.v1.FleetJobs/SubmitJob",
    "/fleet.v1.FleetJobs/CancelJob",
    "/fleet.v1.FleetProfiles/CreateProfile",
    "/fleet.v1.FleetProfiles/ShareProfile",
    "/fleet.v1.FleetProfiles/UnshareProfile",
    "/fleet.v1.FleetLayers/SetPlatformLayer",
    "/fleet.v1.FleetLayers/SetBoxLayer",
    "/fleet.v1.FleetCapabilityAdmin/GrantCapability",
    "/fleet.v1.FleetCapabilityAdmin/RevokeCapability",
    "/fleet.v1.FleetJudge/SubmitJudge",
    "/fleet.v1.FleetBatches/SubmitBatch",
    "/fleet.v1.FleetCredentials/PutCredential",
    "/fleet.v1.FleetCredentials/DeleteCredential",
    "/fleet.v1.FleetCredentials/VerifyCredential",
    "/fleet.v1.FleetRepos/AddRepo",
    "/fleet.v1.FleetRepos/RemoveRepo",
    "/fleet.v1.FleetHosts/AddHost",
    "/fleet.v1.FleetHosts/RemoveHost",
    "/fleet.v1.FleetHosts/ApproveHostPrivate",
    "/fleet.v1.FleetHosts/RevokeHostPrivate",
    "/fleet.v1.FleetSession/EndSession",
    "/fleet.v1.FleetAccount/CreateApiToken",
    "/fleet.v1.FleetAccount/RevokeApiToken",
    "/fleet.v1.FleetAccount/DeletePasskey",
    "/fleet.v1.FleetAccount/CreateDeviceCode",
    "/fleet.v1.FleetManagedBoxes/CreateManagedBox",
    "/fleet.v1.FleetManagedBoxes/DeleteManagedBox",
    "/fleet.v1.FleetBoxTokens/IssueBoxToken",
    "/fleet.v1.FleetBoxTokens/RevokeBoxToken",
    "/fleet.v1.FleetWork/CreateWorkProject",
    "/fleet.v1.FleetWork/SetWorkSlices",
    "/fleet.v1.FleetWork/AddWorkItem",
    "/fleet.v1.FleetWork/AddWorkDep",
    "/fleet.v1.FleetWork/RemoveWorkDep",
    "/fleet.v1.FleetWork/CancelWork",
    "/fleet.v1.FleetWork/UnblockWork",
    "/fleet.v1.FleetWork/NextWork",
    "/fleet.v1.FleetWork/ClaimWork",
    "/fleet.v1.FleetWork/RenewLease",
    "/fleet.v1.FleetWork/ReportAttempt",
    "/fleet.v1.FleetWork/AddWorkNote",
    "/fleet.v1.FleetWork/RecordWorkDefer",
    "/fleet.v1.FleetWork/ResolveWorkDefer",
    "/fleet.v1.FleetWork/ImportWork",
    "/fleet.v1.FleetRetro/OpenRetro",
    "/fleet.v1.FleetRetro/CloseRetro",
    "/fleet.v1.FleetRetro/FileImprovement",
    "/fleet.v1.FleetRetro/DispositionImprovement",
    "/fleet.v1.FleetRetro/RecordPitfall",
    "/fleet.v1.FleetEdit/FileEdit",
    "/fleet.v1.FleetEdit/DecideEdit",
    "/fleet.v1.FleetEnvironments/CreateEnvironment",
    "/fleet.v1.FleetEnvironments/DeleteEnvironment",
    "/fleet.v1.FleetEnvironments/PutEnvironmentSecret",
    "/fleet.v1.FleetEnvironments/DeleteEnvironmentSecret",
    "/fleet.v1.FleetEnvironments/SaveEnvironmentVersion",
    "/fleet.v1.FleetEnvironments/SetEnvironmentDefault",
    "/fleet.v1.FleetEnvironments/ClearEnvironmentDefault",
    "/fleet.v1.FleetMyBox/AddMyBox",
    "/fleet.v1.FleetLogins/RemoveLogin",
    "/fleet.v1.FleetLogins/SetLoginCap",
    "/fleet.v1.FleetLogins/SetLoginMode",
    "/fleet.v1.FleetBoxShell/OpenShell",
    "/fleet.v1.FleetBoxBackups/StartBoxBackup",
    "/fleet.v1.FleetBoxBackups/RestoreBoxBackup",
    "/fleet.v1.FleetBoxBackups/PurgeBoxBackups",
    "/fleet.v1.FleetCliLogin/StartCliLogin",
    "/fleet.v1.FleetCliLogin/PollCliLogin",
    "/fleet.v1.FleetCliLogin/ExchangeCliLogin",
    "/fleet.v1.FleetCliLogin/RevokeOwnCliToken",
    "/fleet.v1.FleetAsks/AnswerAsk",
    "/fleet.v1.FleetAsks/ReopenAsk",
    "/fleet.v1.FleetOwnBox/AddOwnBox",
    "/fleet.v1.FleetOwnBox/RemoveOwnBox",
    "/fleet.v1.FleetOwnBoxEnrol/ExchangeOwnBoxCode",
    "/fleet.v1.FleetOwnBoxEnrol/RenewOwnBoxToken",
    "/fleet.v1.FleetPush/Subscribe",
    "/fleet.v1.FleetPush/Unsubscribe",
];

/// Whether a gRPC path is in [`READ_RPCS`]. Fails closed: any other path is a write.
#[must_use]
pub fn is_read(path: &str) -> bool {
    READ_RPCS.contains(&path)
}

fn is_session_value(value: &[u8]) -> bool {
    value.len() == SESSION_VALUE_LEN
        && value
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// One metadata key as it arrived: absent, present once, or present more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata<'a> {
    /// The key was not sent.
    Absent,
    /// The key was sent once with this value.
    One(&'a [u8]),
    /// The key was sent more than once; no value is trusted.
    Repeated,
}

impl<'a> Metadata<'a> {
    pub(super) fn of<B>(request: &'a Request<B>, key: &str) -> Self {
        let mut values = request.headers().get_all(key).iter();
        match (values.next(), values.next()) {
            (None, _) => Self::Absent,
            (Some(value), None) => Self::One(value.as_bytes()),
            (Some(_), Some(_)) => Self::Repeated,
        }
    }

    const fn is_absent(self) -> bool {
        matches!(self, Self::Absent)
    }
}

/// The credentials a request presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Presented<'a> {
    /// The `authorization` header value.
    pub authorization: Option<&'a [u8]>,
    /// The [`SESSION_HEADER`] metadata.
    pub session: Metadata<'a>,
    /// The [`CSRF_HEADER`] metadata.
    pub csrf: Metadata<'a>,
}

/// The browser session a request authenticated with, set by [`BearerAuth`] next to its
/// [`Caller`]. A handler of a session-only RPC reads this one extension. Its secrets never
/// appear in `Debug` output.
#[derive(Clone)]
pub struct BrowserSession {
    caller: Caller,
    cookie: Secret,
    username: String,
    csrf: Secret,
}

impl BrowserSession {
    /// The signed-in user.
    #[must_use]
    pub const fn caller(&self) -> Caller {
        self.caller
    }

    /// The session cookie value, for ending this session or proving it is live.
    #[must_use]
    pub fn cookie(&self) -> &[u8] {
        self.cookie.expose().as_bytes()
    }

    /// The signed-in user's name.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The session's CSRF token.
    #[must_use]
    pub fn csrf(&self) -> &[u8] {
        self.csrf.expose().as_bytes()
    }
}

impl std::fmt::Debug for BrowserSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserSession")
            .field("caller", &self.caller)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// What [`BearerAuth::resolve_request`] found.
#[derive(Debug, Clone)]
pub struct Authorized {
    /// The caller and Box binding, as [`BearerAuth::resolve`] yields them.
    pub resolved: Resolved,
    /// The browser session, when the request used one.
    pub session: Option<BrowserSession>,
}

impl BearerAuth {
    /// Authenticates a request by whichever credential it presented: a browser session or an
    /// `authorization` header.
    ///
    /// Without the session arm any [`SESSION_HEADER`] is refused. A request with both is refused
    /// with [`SESSION_AND_BEARER`]. Without a session this is [`BearerAuth::resolve`].
    ///
    /// # Errors
    ///
    /// The errors of [`BearerAuth::resolve`]; for a session, `UNAUTHENTICATED` with
    /// [`SESSION_INVALID`], and `PERMISSION_DENIED` with [`SESSION_NOT_ON_LISTENER`],
    /// [`SESSION_NOT_FOR_SERVICE`], [`ADMIN_REQUIRED`], [`CSRF_REQUIRED`] or [`CSRF_INVALID`].
    pub async fn resolve_request(
        &self,
        path: &str,
        presented: &Presented<'_>,
    ) -> Result<Authorized, Status> {
        if requirement(path) == Requirement::Anonymous {
            return Ok(Authorized {
                resolved: self.resolve(path, None).await?,
                session: None,
            });
        }
        if !self.session_arm && !presented.session.is_absent() {
            return Err(Status::permission_denied(SESSION_NOT_ON_LISTENER));
        }
        match (presented.authorization, presented.session) {
            (Some(_), session) if !session.is_absent() => {
                Err(Status::unauthenticated(SESSION_AND_BEARER))
            }
            (_, Metadata::Absent) => Ok(Authorized {
                resolved: self.resolve(path, presented.authorization).await?,
                session: None,
            }),
            (_, Metadata::Repeated) => Err(Status::unauthenticated(SESSION_INVALID)),
            (_, Metadata::One(cookie)) => self.session_request(path, cookie, presented.csrf).await,
        }
    }

    async fn session_request(
        &self,
        path: &str,
        cookie: &[u8],
        csrf: Metadata<'_>,
    ) -> Result<Authorized, Status> {
        let needed = requirement(path);
        if matches!(needed, Requirement::Box | Requirement::Unknown) {
            return Err(Status::permission_denied(SESSION_NOT_FOR_SERVICE));
        }
        let unavailable = |_| Status::unavailable("user lookup unavailable");
        let users = self
            .users
            .as_ref()
            .filter(|_| is_session_value(cookie))
            .ok_or_else(|| Status::unauthenticated(SESSION_INVALID))?;
        let owner = users
            .resolve_session(cookie, |owner| session_checks(path, needed, csrf, owner))
            .await
            .map_err(unavailable)?
            .ok_or_else(|| Status::unauthenticated(SESSION_INVALID))??;
        let caller = Caller {
            user_id: owner.user_id,
            is_admin: owner.is_admin,
        };
        let cookie = std::str::from_utf8(cookie)
            .map_err(|_| Status::unauthenticated(SESSION_INVALID))?
            .to_owned();
        let csrf = String::from_utf8(owner.csrf.expose().to_vec())
            .map_err(|_| Status::unauthenticated(SESSION_INVALID))?;
        Ok(Authorized {
            resolved: Resolved {
                caller: Some(caller),
                box_caller: None,
                credential: Some(Credential::Session),
            },
            session: Some(BrowserSession {
                caller,
                cookie: Secret::new(cookie),
                username: owner.username,
                csrf: Secret::new(csrf),
            }),
        })
    }
}

fn session_checks(
    path: &str,
    needed: Requirement,
    csrf: Metadata<'_>,
    owner: &SessionOwner,
) -> Result<(), Status> {
    let caller = Caller {
        user_id: owner.user_id,
        is_admin: owner.is_admin,
    };
    let admin_refused = match needed {
        Requirement::Admin => !admin_allowed(Some(caller)),
        Requirement::AdminUnknown => true,
        _ => false,
    };
    if admin_refused {
        return Err(Status::permission_denied(ADMIN_REQUIRED));
    }
    if is_read(path) {
        return Ok(());
    }
    match csrf {
        Metadata::Absent => Err(Status::permission_denied(CSRF_REQUIRED)),
        Metadata::Repeated => Err(Status::permission_denied(CSRF_INVALID)),
        Metadata::One(token) if !constant_time_eq(token, owner.csrf.expose()) => {
            Err(Status::permission_denied(CSRF_INVALID))
        }
        Metadata::One(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const PROTOS: [&str; 4] = [
        include_str!("../../../fleet-proto/proto/fleet/v1/fleet.proto"),
        include_str!("../../../fleet-proto/proto/fleet/v1/ask.proto"),
        include_str!("../../../fleet-proto/proto/fleet/v1/own_box.proto"),
        include_str!("../../../fleet-proto/proto/fleet/v1/push.proto"),
    ];

    fn proto_rpcs() -> Vec<String> {
        let mut service = None;
        let mut rpcs = Vec::new();
        for line in PROTOS.iter().flat_map(|proto| proto.lines()).map(str::trim) {
            if let Some(rest) = line.strip_prefix("service ") {
                service = rest.split_whitespace().next();
            } else if let Some(rest) = line.strip_prefix("rpc ") {
                let method = rest.split('(').next().unwrap_or_default().trim();
                let service = service.unwrap_or_default();
                rpcs.push(format!("/fleet.v1.{service}/{method}"));
            }
        }
        rpcs
    }

    #[test]
    fn every_session_rpc_is_classified_read_or_write_exactly_once() {
        let rpcs = proto_rpcs();
        assert!(rpcs.len() > READ_RPCS.len() + WRITE_RPCS.len(), "{rpcs:?}");
        let mut unclassified = Vec::new();
        for rpc in &rpcs {
            let reached = !matches!(
                requirement(rpc),
                Requirement::Box | Requirement::Unknown | Requirement::AdminUnknown
            );
            let read = READ_RPCS.contains(&rpc.as_str());
            let write = WRITE_RPCS.contains(&rpc.as_str());
            if reached != (read ^ write) || (read && write) {
                unclassified.push(rpc.as_str());
            }
        }
        assert_eq!(unclassified, Vec::<&str>::new());
        let known: BTreeSet<&str> = rpcs.iter().map(String::as_str).collect();
        for listed in READ_RPCS.iter().chain(&WRITE_RPCS) {
            assert!(known.contains(listed), "{listed} is not in a proto file");
        }
    }

    #[test]
    fn a_path_outside_the_read_list_is_a_write() {
        for path in [
            "/fleet.v1.FleetJobs/GetJobX",
            "/fleet.v1.FleetJobs/",
            "GetJob",
            "",
            "/fleet.v1.FleetWork/NextWork",
        ] {
            assert!(!is_read(path), "{path}");
        }
        assert!(is_read("/fleet.v1.FleetJobs/GetJob"));
    }
}
