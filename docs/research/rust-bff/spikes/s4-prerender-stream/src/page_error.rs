//! F22: map a failed fleet-server call to an HTTP status and a fixed JSON body.
//!
//! Copies the fleet-ui `raise()` and `pageStatus()` table: Unauthenticated is
//! 401 (the SPA sends the user to `/login?next=`), `NotFound` 404,
//! `PermissionDenied` 403, Unavailable and `DeadlineExceeded` 503, every other
//! code 500. A call that outlives the upstream call timeout is 503. The body
//! never carries RPC text.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use tonic::Code;

use crate::session::error_json;

/// Page message for 403, copied from fleet-ui `PAGE_MESSAGES`.
pub const MESSAGE_FORBIDDEN: &str = "You do not have access to this page.";
/// Page message for 404.
pub const MESSAGE_NOT_FOUND: &str = "Not found.";
/// Page message for 500 and every status without its own message.
pub const MESSAGE_INTERNAL: &str = "Something went wrong.";
/// Page message for 503.
pub const MESSAGE_UNAVAILABLE: &str = "Fleet server is unreachable. Try again.";

/// How a page data call failed, as the browser sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    /// 401 `{"error":"unauthenticated"}` with no message: no valid session.
    Unauthenticated,
    /// 403 with [`MESSAGE_FORBIDDEN`].
    Forbidden,
    /// 404 with [`MESSAGE_NOT_FOUND`].
    NotFound,
    /// 503 with [`MESSAGE_UNAVAILABLE`].
    Unavailable,
    /// 500 with [`MESSAGE_INTERNAL`].
    Internal,
}

impl PageError {
    /// The page error for a gRPC status code. `FailedPrecondition` is 500 (decision 3 = A).
    pub const fn from_code(code: Code) -> Self {
        match code {
            Code::Unauthenticated => Self::Unauthenticated,
            Code::PermissionDenied => Self::Forbidden,
            Code::NotFound => Self::NotFound,
            Code::Unavailable | Code::DeadlineExceeded => Self::Unavailable,
            _ => Self::Internal,
        }
    }

    /// The HTTP status this error answers with.
    pub const fn status(self) -> StatusCode {
        match self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The `error` field of this error's JSON body.
    pub(crate) const fn error_name(self) -> &'static str {
        match self {
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not found",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    const fn message(self) -> Option<&'static str> {
        match self {
            Self::Unauthenticated => None,
            Self::Forbidden => Some(MESSAGE_FORBIDDEN),
            Self::NotFound => Some(MESSAGE_NOT_FOUND),
            Self::Unavailable => Some(MESSAGE_UNAVAILABLE),
            Self::Internal => Some(MESSAGE_INTERNAL),
        }
    }

    /// The page error for a failed call: `None` is a timeout, so [`Self::Unavailable`].
    pub(crate) const fn from_failure(code: Option<Code>) -> Self {
        match code {
            Some(code) => Self::from_code(code),
            None => Self::Unavailable,
        }
    }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        error_json(self.status(), self.error_name(), self.message())
    }
}

/// Await one upstream call under `limit`, mapping a failure through [`PageError::from_code`].
///
/// # Errors
///
/// [`PageError::Unavailable`] when `limit` passes first, else the mapped status code.
pub(crate) async fn call<T>(
    limit: std::time::Duration,
    fut: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, PageError> {
    call_code(limit, fut).await.map_err(PageError::from_failure)
}

/// Await one upstream call under `limit`, keeping the raw failure code.
///
/// # Errors
///
/// `None` when `limit` passes first, else the call's status code.
pub(crate) async fn call_code<T>(
    limit: std::time::Duration,
    fut: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, Option<Code>> {
    tokio::time::timeout(limit, fut)
        .await
        .map_err(|_| None)?
        .map(tonic::Response::into_inner)
        .map_err(|status| Some(status.code()))
}
