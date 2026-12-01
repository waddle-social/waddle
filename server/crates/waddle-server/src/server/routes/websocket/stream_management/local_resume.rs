//! Same-process XEP-0198 resume cleanup: ask the connection that still owns a
//! session on this node to detach so its resource snapshot is stored.

use jid::BareJid;
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::registry::ConnectionRegistry;

/// Capture one local owner and let that owner's task validate `h` before
/// interrupting I/O. After enqueue, wait through its cleanup acknowledgment:
/// a handshake timer cannot turn an accepted detach into a premature miss.
/// An owner that refuses the detach because `h` is not valid for the session
/// answers why, and keeps the session.
pub(super) async fn request_validated_local_resume(
    registry: &ConnectionRegistry,
    stream_id: &SmSessionId,
    requester_bare_jid: &BareJid,
    h: u32,
) -> Result<LocalForcedDetachOutcome, waddle_xmpp::stream_management::SmResumeRejection> {
    use waddle_xmpp::registry::LocalResumeReply;
    let Some(jid) = registry.sm_stream_owner(stream_id) else {
        return Ok(LocalForcedDetachOutcome::NotLiveLocally);
    };
    let Some(entry) = registry.entry(&jid) else {
        return Ok(LocalForcedDetachOutcome::NotLiveLocally);
    };
    if !entry.is_locally_hosted() || entry.sm_stream_id().as_ref() != Some(stream_id) {
        return Ok(LocalForcedDetachOutcome::NotLiveLocally);
    }
    if jid.to_bare() != *requester_bare_jid {
        return Ok(LocalForcedDetachOutcome::IdentityMismatch);
    }
    let Some(binding_ref) = entry.binding_ref().cloned() else {
        return Ok(LocalForcedDetachOutcome::NotLiveLocally);
    };
    let Some(control) = entry.resume_control() else {
        return Ok(LocalForcedDetachOutcome::NotLiveLocally);
    };
    match control
        .request(
            binding_ref,
            stream_id.clone(),
            requester_bare_jid.clone(),
            h,
        )
        .await
    {
        LocalResumeReply::Detached => Ok(LocalForcedDetachOutcome::Detached),
        LocalResumeReply::IdentityMismatch => Ok(LocalForcedDetachOutcome::IdentityMismatch),
        LocalResumeReply::NotPersisted => Ok(LocalForcedDetachOutcome::NotLiveLocally),
        LocalResumeReply::Rejected(reason) => Err(reason),
    }
}

/// This node's local outcome of a force-detach request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalForcedDetachOutcome {
    /// Identity matched: the connection attempted `<conflict/>`, closed, and ran
    /// its normal XEP-0198 detach-for-resume cleanup — a persisted snapshot
    /// should now be readable.
    Detached,
    /// The requester's bare JID did not match the live connection's own
    /// bound JID.
    IdentityMismatch,
    /// No live local connection is currently publishing this stream id (the
    /// registry isn't wired yet, the reverse-index lookup missed, the
    /// looked-up entry no longer carries this stream id, the connection's
    /// own force-detach channel is already closed, or the connection did
    /// not answer within `budget`). The asking node should re-check
    /// persistence and retry.
    NotLiveLocally,
}
