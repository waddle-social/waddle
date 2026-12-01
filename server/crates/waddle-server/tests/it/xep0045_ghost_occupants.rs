//! XEP-0045 "Ghost Users": who may remove an occupant, and who may not.
//!
//! The service removes an occupant on a delivery-related error and then treats
//! it as having sent unavailable presence. That removal is the room's act: it
//! carries the §7.14 unavailable broadcast to the remaining occupants. A node
//! recovering a stalled groupchat obligation without the room's cleanup sweep
//! therefore has no eviction to make, and must keep owing the copy.
#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "ingress_cases/muc_progress_support.rs"]
pub mod muc_progress_support;
use ingress_support::IngressFixture;
