use std::fmt;
use std::path::PathBuf;

/// Errors from fleetd.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A config value or environment override could not be used.
    InvalidValue {
        /// Name of the setting or variable.
        name: &'static str,
        /// The rejected value.
        value: String,
    },
    /// The config file is not valid TOML for fleetd.
    ConfigFile(toml::de::Error),
    /// A file or socket operation failed.
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// A listener or signal handler failed.
    Runtime(std::io::Error),
    /// The SQLite queue failed.
    Db(sqlx::Error),
    /// Applying the schema migrations failed.
    Migrate(sqlx::migrate::MigrateError),
    /// A stored or incoming JSON document could not be handled.
    Json(serde_json::Error),
    /// A write was attempted on a queue opened for inspection.
    ReadOnly,
    /// The server answered a call with a gRPC error. Display shows the code only, never the
    /// server's message, and the status is not exposed as the error source.
    Rpc(Box<tonic::Status>),
    /// The first enrolment of a managed box failed until its boot deadline.
    Enrol(crate::enrol::EnrolFailure),
    /// Managed mode cannot start. The text is fixed and holds no operator value.
    Managed(&'static str),
    /// Own-box mode cannot start. The text is fixed and holds no operator value.
    OwnBox(&'static str),
    /// The server acknowledged no event that was sent, so the queue cannot advance.
    AckIgnored {
        /// The `acked_through_seq` the server returned.
        acked_through: u64,
    },
}

impl Error {
    /// The process exit status: [`crate::enrol::TERMINAL_EXIT_STATUS`] when a restart cannot
    /// help, 1 otherwise.
    pub fn exit_status(&self) -> u8 {
        match self {
            Self::Enrol(failure) if failure.is_terminal() => crate::enrol::TERMINAL_EXIT_STATUS,
            Self::OwnBox(_) => crate::enrol::TERMINAL_EXIT_STATUS,
            _ => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidValue { name, value } => write!(f, "invalid {name} value: {value:?}"),
            Self::ConfigFile(err) => write!(f, "invalid config file: {err}"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Runtime(err) => write!(f, "runtime error: {err}"),
            Self::Db(err) => write!(f, "queue database error: {err}"),
            Self::Migrate(err) => write!(f, "queue migration error: {err}"),
            Self::Json(err) => write!(f, "json error: {err}"),
            Self::ReadOnly => write!(f, "queue was opened read-only"),
            Self::Rpc(status) => write!(f, "server call failed with code {:?}", status.code()),
            Self::Enrol(failure) => write!(f, "managed box could not enrol: {failure}"),
            Self::Managed(reason) => write!(f, "managed mode: {reason}"),
            Self::OwnBox(reason) => write!(f, "own box mode: {reason}"),
            Self::AckIgnored { acked_through } => {
                write!(
                    f,
                    "server acknowledged no sent event (through {acked_through})"
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigFile(err) => Some(err),
            Self::Io { source, .. } | Self::Runtime(source) => Some(source),
            Self::Db(err) => Some(err),
            Self::Migrate(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::InvalidValue { .. }
            | Self::ReadOnly
            | Self::Rpc(_)
            | Self::Managed(_)
            | Self::OwnBox(_)
            | Self::Enrol(_)
            | Self::AckIgnored { .. } => None,
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

impl From<sqlx::migrate::MigrateError> for Error {
    fn from(err: sqlx::migrate::MigrateError) -> Self {
        Self::Migrate(err)
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}
