//! Facade re-exporting SM persistence from `waddle-sm` and retaining
//! tests coupled to `waddle-server` ingress fixtures.

pub use waddle_sm::sm_persistence::codec;
pub use waddle_sm::sm_persistence::revisioned;
pub use waddle_sm::sm_persistence::{bootstrap_portable_sm_owner_schema, DatabaseSmPersistence};

#[cfg(test)]
mod server_ingress_append_tests;
