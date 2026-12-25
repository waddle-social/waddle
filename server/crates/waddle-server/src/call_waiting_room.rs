//! The waiting room of a room call: the gate, knocks, answers and notices.

pub(crate) mod delivery;
pub(crate) mod expiry;
mod gate;
pub(crate) mod knock;
pub(crate) mod moderation;
mod notice_store;

use tokio::sync::Notify;

pub(crate) use self::gate::{admitted, refusal};
pub use self::gate::{AccountStanding, AdmissionGate, AdmissionRequest, WaitingRoomRefusal};

/// Wakes notice delivery. A transition signals just before it commits, so a
/// pass can miss it; the next tick finds it.
pub(crate) static NOTICE_WAKE: Notify = Notify::const_new();

pub(crate) fn signal() {
    NOTICE_WAKE.notify_waiters();
}
