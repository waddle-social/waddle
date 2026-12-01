//! #1805: ordinary local delivery must retain the proof needed by the detach drain.
use super::{
    commit_submission, detach, Arc, Blocklist, DetachingSocket, EffectMessageIdentity,
    IngressEffectIntent, IngressFixture, Message, Stanza, STREAM,
};
use crate::ingress::execute::execute_effects;
use crate::ingress::maintenance::{run_maintenance_pass, MaintenanceBudget};
use crate::ingress::{ExternalOutcome, RecoveryEnvironment};
use crate::server::routes::interpret::effects::delivery::PeerDeliveryKind;
use crate::server::routes::interpret::effects::{ImmediateSink, PlanSink};
use crate::server::routes::interpret::{
    deliver_direct_to_full_with_registered_remote, deliver_peer_to_full_with_registered_remote,
};
use waddle_xmpp::stream_management::SmSessionRegistry;

async fn fail_live_write(socket: &mut DetachingSocket) {
    use crate::server::routes::websocket::outbound::{handle_outbound_stanza, OutboundAuthority};
    use crate::server::routes::websocket::timers::TransportTimers;
    let lifecycle = crate::node_lifecycle::NodeLifecycle::new();
    let permit = lifecycle.admit().expect("live write permit");
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut sink = Box::pin(futures::sink::unfold((), |(), _: Message| async {
        Err::<(), std::io::Error>(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "transport closed after SM recording",
        ))
    }));
    let mut reader = futures::stream::pending::<Result<Message, std::convert::Infallible>>();
    let queued = socket.rx.try_recv().expect("actor-produced frame");
    assert!(
        !handle_outbound_stanza(
            &mut sink,
            &mut reader,
            &socket.state,
            &mut socket.conn,
            &mut TransportTimers::new(),
            queued,
            OutboundAuthority {
                permit: &permit,
                shutdown: &shutdown
            },
        )
        .await,
        "failed transport write closes the live handler"
    );
}
