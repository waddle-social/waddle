//! XEP-0160 §2 offline recovery preserves Waddle's archive order across resources.
//!
//! A live negative-priority phone retains A's SM custody. A tablet's first
//! available presence must defer B, then retry after A is acknowledged without
//! requiring another presence stanza.

#[path = "pending_delivery_ws_support/mod.rs"]
pub mod pending_delivery_ws_support;
#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use pending_delivery_ws_support::{
    ack, barrier_without_message, enable, message, presence, recv, PendingFixture,
};
use std::time::Duration;
use waddle_xmpp::stream_management::SM_NS;
