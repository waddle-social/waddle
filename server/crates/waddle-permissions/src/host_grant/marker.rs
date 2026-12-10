//! The SpiceDB schema definition that holds projection markers.
//!
//! The built-in authorization schema still declares it; the host-grant
//! projection that wrote markers into it was removed with the host-grant
//! store, and the schema definition stays until the schema is versioned
//! again.

/// Schema definition that holds only projection markers.
pub const HOST_GRANT_PROJECTION_DEFINITION: &str = "waddle_grant_projection";

/// Relation from a lifecycle's marker resource to its stamp.
pub const HOST_GRANT_PROJECTION_MARKER_RELATION: &str = "marker";
