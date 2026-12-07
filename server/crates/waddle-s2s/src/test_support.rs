//! Shared S2S integration test fixtures (transport PKI/loopback, routed deployments,
//! and fake outbound MUC). Compiled only under the `test-fixtures` feature.
#![allow(dead_code, unused_imports)]

pub mod remote_muc;
pub mod routing;
pub mod transport;
