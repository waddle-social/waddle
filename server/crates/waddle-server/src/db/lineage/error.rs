use thiserror::Error;

use super::{DeploymentUuid, LineageUuid};

/// Fail-closed lineage attestation errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LineageError {
    #[error("database lineage row is missing")]
    MissingRow,

    #[error("database lineage uses unknown format {found}")]
    UnknownFormat { found: i64 },

    #[error("database lineage table is malformed: {detail}")]
    MalformedTable { detail: String },

    #[error("database lineage {field} is not a UUID: {value}")]
    InvalidUuid { field: &'static str, value: String },

    #[error("configured deployment UUID {configured} does not match persisted deployment UUID {persisted}")]
    DeploymentUuidMismatch {
        configured: DeploymentUuid,
        persisted: DeploymentUuid,
    },

    #[error("database lineage is bound to deployment UUID {persisted}, but WADDLE_DEPLOYMENT_UUID is unset")]
    DeploymentUuidUnconfigured { persisted: DeploymentUuid },

    #[error("protocol epoch {epoch} is bound to lineage {recorded}, but this database's lineage is {attested}")]
    EpochLineageMismatch {
        epoch: i64,
        recorded: String,
        attested: LineageUuid,
    },

    #[error("WADDLE_DEPLOYMENT_UUID must be configured for lineage enrollment or adoption")]
    DeploymentUuidRequired,
}
