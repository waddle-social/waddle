//! Server-to-server transport, destination classification, and routing for Waddle.

pub mod destination;
pub mod s2s;
#[cfg(feature = "test-fixtures")]
pub mod test_support;
