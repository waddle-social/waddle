//! Authorization handoff traits and bookmark-version token between S2S transport/routing
//! and the host-grant authority in `waddle-server`.

use std::fmt::Debug;
use std::future::Future;
use std::io;
use std::pin::Pin;

use jid::BareJid;
use minidom::Element;
use uuid::Uuid;

use crate::s2s::conn::{AuthenticationStrength, VerifiedPeerStream};

/// Authorization grant checked at the TLS staging boundary for a protected
/// Space reply or event notification.
pub trait RemoteSpaceGrant: Send + Sync + Debug {
    /// Check the authorized addresses, stanza shape, and stream assurance.
    fn permits_remote_effect(&self, stanza: &Element, strength: AuthenticationStrength) -> bool;

    /// Whether `stanza` is a protected Space bookmark event carrying a payload.
    fn remote_bookmark_has_payload(&self, stanza: &Element) -> bool;

    /// Check synchronously whether the grant's authorization fence is still
    /// current (used for in-process co-hosted replies).
    fn admit_sync(&self) -> bool;

    /// Stage protected bytes onto the established TLS session while holding
    /// the authorization fence. Returns `None` if authorization expired
    /// before staging; otherwise returns the single-shot staging result.
    fn admit_remote_stage<'a>(
        &'a self,
        has_bookmark_payload: bool,
        stage: Box<dyn FnOnce() -> io::Result<()> + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Option<io::Result<()>>> + Send + 'a>>;
}

/// Authorization grant checked at the TLS staging boundary for a durable
/// remote Space deletion notice.
pub trait SpaceDeletionGrant: Send + Sync + Debug {
    /// Verify that `stream` and `stanza` match the exact saved remote Space
    /// subscriber and deletion notice policy.
    fn permits_stream(&self, stanza: &Element, stream: &VerifiedPeerStream) -> bool;

    /// Stage the deletion notice bytes onto the established TLS session
    /// while holding durable staging custody and the authorization fence.
    fn admit_remote_stage<'a>(
        &'a self,
        stage: Box<dyn FnOnce() -> io::Result<()> + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Option<io::Result<()>>> + Send + 'a>>;
}

/// Opaque committed bookmark-version identity carried through
/// [`super::SpacePublication`] between the Spaces publisher and its
/// remote-notification worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceBookmarkVersionToken {
    pub lifecycle: Uuid,
    pub incarnation: Uuid,
    pub room: BareJid,
    pub operation: Uuid,
    pub present: bool,
}
