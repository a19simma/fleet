//! Command stubs for `fleet asks`, `fleet answer` and `fleet box own` (ADR-0101, ADR-0105).
//!
//! The server answers every Ask and Own Box call with `UNIMPLEMENTED` until the Wave 1 lanes
//! land, so each command refuses with fixed text and opens no connection.

use super::CliError;

const ASKS_NOT_BUILT: &str = "asks are not built yet";
const OWN_BOXES_NOT_BUILT: &str = "own boxes are not built yet";

/// `fleet asks`.
///
/// # Errors
///
/// Always: asks are not built yet.
pub fn list() -> Result<(), CliError> {
    Err(CliError::Refused(ASKS_NOT_BUILT))
}

/// `fleet answer <id>`. The id is not read: the stub refuses before any parse.
///
/// # Errors
///
/// Always: asks are not built yet.
pub fn answer(_id: &str) -> Result<(), CliError> {
    Err(CliError::Refused(ASKS_NOT_BUILT))
}

/// `fleet box own`.
///
/// # Errors
///
/// Always: own boxes are not built yet.
pub fn own_box() -> Result<(), CliError> {
    Err(CliError::Refused(OWN_BOXES_NOT_BUILT))
}
