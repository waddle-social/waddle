use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

use super::LineageError;

/// The UUID minted for a durable database boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineageUuid(pub Uuid);

impl LineageUuid {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for LineageUuid {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for LineageUuid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for LineageUuid {
    type Err = LineageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value)
            .map(Self)
            .map_err(|_| LineageError::InvalidUuid {
                field: "lineage_uuid",
                value: value.to_string(),
            })
    }
}

/// The operator-provided UUID identifying one Waddle deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeploymentUuid(pub Uuid);

impl fmt::Display for DeploymentUuid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for DeploymentUuid {
    type Err = LineageError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value)
            .map(Self)
            .map_err(|_| LineageError::InvalidUuid {
                field: "deployment_uuid",
                value: value.to_string(),
            })
    }
}

/// The persisted `_lineage` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageRecord {
    pub format: i64,
    pub lineage_uuid: LineageUuid,
    pub deployment_uuid: DeploymentUuid,
}

/// Explicit operator action requested through `WADDLE_DB_LINEAGE_ACTION`.
///
/// `Adopt` carries a list because one deployment can span several durable
/// boundaries (each with its own lineage UUID); a post-restore adoption
/// names every boundary's expected old UUID in one one-shot action:
/// `adopt=<uuid>[,<uuid>...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineageAction {
    Enroll,
    Adopt(Vec<LineageUuid>),
}
