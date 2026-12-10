//! Durable stream management and pending delivery storage for Waddle.

pub mod pending_delivery;
pub mod sm_authority;
pub mod sm_persistence;
pub mod sm_promotion;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod writer;
