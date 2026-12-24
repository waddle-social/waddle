use jid::{BareJid, FullJid};
use waddle_sfu::CallCorrelationId;
use waddle_xmpp::telemetry::attributes::{
    CallSetupFailureReason, CallSignalEvent, MetricAttribute, SfuDenialReason, TenantLabel,
};

use super::WebSocketState;

pub(crate) enum CallSignalTarget<'a> {
    Peer(&'a BareJid),
    Room(&'a BareJid),
}

pub(crate) fn record_call_signal(
    event: CallSignalEvent,
    user: &BareJid,
    target: Option<CallSignalTarget<'_>>,
) {
    match target {
        Some(CallSignalTarget::Peer(peer)) => tracing::info!(
            event = event.value(),
            user = %user,
            peer = %peer,
            "call signaling event"
        ),
        Some(CallSignalTarget::Room(room)) => tracing::info!(
            event = event.value(),
            user = %user,
            room = %room,
            "call signaling event"
        ),
        None => tracing::info!(
            event = event.value(),
            user = %user,
            "call signaling event"
        ),
    }
    waddle_xmpp::counter_add!(
        "waddle.call.signaling",
        "1",
        "JMI and Muji call-signaling events.",
        1,
        event,
    );
}

/// Project a token-gate denial into the closed call-setup failure
/// taxonomy (#1452). The Muji gate runs *before* IQ dispatch, so a
/// denial here means the sans-I/O Jingle handler never opened its own
/// attempt — the caller records the attempted/failed pair together.
fn setup_failure_reason(reason: SfuDenialReason) -> CallSetupFailureReason {
    match reason {
        SfuDenialReason::MembershipDenied => CallSetupFailureReason::MembershipDenied,
        SfuDenialReason::RoomNotFound => CallSetupFailureReason::RoomNotFound,
        SfuDenialReason::NotAuthorized => CallSetupFailureReason::NotAuthorized,
        // The gate's internal errors are room-registry/actor faults hit
        // during the membership check — the SFU was never contacted, so
        // labelling them `token_mint_failed` would point on-call at
        // LiveKit credentials during a MUC-registry incident.
        SfuDenialReason::InternalError => CallSetupFailureReason::MembershipCheckFailed,
    }
}

/// The bounded `tenant` label of the account domain a call request came
/// from: the tenant running that account domain, or `unknown` when none does.
/// For the gates that run before a connection's tenant is at hand.
pub(crate) fn account_tenant_label(state: &WebSocketState, account_domain: &str) -> TenantLabel {
    state
        .deps
        .app_state
        .tenant_resolver
        .tenant_for_account_domain(account_domain)
        .map_or(TenantLabel::UNKNOWN, |tenant| {
            TenantLabel::of(&tenant.tenant_id)
        })
}

/// The bounded `tenant` label of a room call: the tenant whose MUC service
/// `room` is at, which owns the call (ADR-0023). A request naming a room no
/// tenant runs is the requesting account's.
pub(crate) fn room_call_tenant_label(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
) -> TenantLabel {
    state
        .deps
        .app_state
        .tenant_resolver
        .tenant_for_muc_domain(room.domain().as_str())
        .map_or_else(
            || account_tenant_label(state, requester.domain().as_str()),
            |tenant| TenantLabel::of(&tenant.tenant_id),
        )
}

pub(crate) fn record_sfu_token_denial(
    room: &BareJid,
    user: &BareJid,
    reason: SfuDenialReason,
    tenant: TenantLabel,
) {
    // For a Muji call the MUC room JID *is* the LiveKit room name, so
    // the same correlation key the client and the webhook derive is
    // available here without any new wire field.
    let correlation = CallCorrelationId::for_room_name(&room.to_string());
    tracing::warn!(
        room = %room,
        call.id = %correlation,
        user = %user,
        reason = reason.value(),
        "SFU token request denied"
    );
    waddle_xmpp::telemetry::call::increment_sfu_token_denied(reason);
    waddle_xmpp::telemetry::call::record_call_setup_rejected(setup_failure_reason(reason), tenant);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jmi_signal_emits_info_with_bare_jids_and_counter() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::INFO)
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let user: BareJid = "alice@example.com".parse().expect("valid user JID");
        let peer: BareJid = "bob@example.com".parse().expect("valid peer JID");

        record_call_signal(
            CallSignalEvent::JmiPropose,
            &user,
            Some(CallSignalTarget::Peer(&peer)),
        );

        assert_eq!(
            metrics.counter_sum("waddle.call.signaling", &[("event", "jmi_propose")]),
            Some(1)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.signaling"),
            Some("1".to_string())
        );
        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        assert!(logs.contains("\"level\":\"INFO\""), "{logs}");
        assert!(logs.contains("jmi_propose"), "{logs}");
        assert!(logs.contains("alice@example.com"), "{logs}");
        assert!(logs.contains("bob@example.com"), "{logs}");
    }
}
