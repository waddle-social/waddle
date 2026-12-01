//! XEP-0198 §4: even a single pending delivery prompts its durable custody ACK.

#[path = "pending_delivery_ws_support/mod.rs"]
pub mod pending_delivery_ws_support;
#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use pending_delivery_ws_support::{ack, enable, message, presence, recv, PendingFixture};
use waddle_xmpp::stream_management::{DEFAULT_ACK_REQUEST_THRESHOLD, SM_NS};
