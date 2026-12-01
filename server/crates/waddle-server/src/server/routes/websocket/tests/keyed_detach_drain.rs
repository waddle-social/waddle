//! Issue #1789: a frame queued on a registered socket carries its origin's ingress
//! obligation, and the production detach cleanup keys the XEP-0198 replay append
//! with it. Driven through `cleanup_connection_shutdown`, not the drain helper, so
//! both drains and the session store are the real ones.

use super::super::cleanup::{cleanup_connection_shutdown, ConnectionShutdownOutcome};
use super::Message;
use super::{
    create_test_session, create_test_websocket_state_with_extension_manager,
    empty_extension_manager, mpsc, stanza_to_xml, Arc, Blocklist, ConnectionPhase, DatabasePool,
    FullJid, InMemorySmSessionRegistry, OutboundStanza, Stanza, TestStateOverrides, WebSocketState,
    WsConnState,
};
use crate::ingress::commit::commit_submission;
use crate::ingress::test_support::IngressFixture;
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent, MessageKey};
use waddle_xmpp::stream_management::{
    SmFrameProvenance, SmIngressAppendKey, SmIngressReceiptKind, SmKeyedAppendOutcome,
    SmRelayedAppendObligation, SmSessionRegistry as _,
};

const STREAM: &str = "keyed-detach-drain";

struct DetachingSocket {
    fixture: IngressFixture,
    state: Arc<WebSocketState>,
    sm: Arc<InMemorySmSessionRegistry>,
    recipient: FullJid,
    conn: WsConnState,
    tx: mpsc::Sender<OutboundStanza>,
    rx: mpsc::Receiver<OutboundStanza>,
}

/// Commit a canonical direct route to the socket's resource, as the origin would.
async fn committed_obligation(socket: &DetachingSocket) -> (Stanza, SmRelayedAppendObligation) {
    let mut submission = socket.fixture.submission(None, "drained once");
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: socket.recipient.to_bare(),
        fanout: vec![socket.recipient.clone()],
        route_identity: EffectMessageIdentity::capture_ordinal(0),
    };
    let receipt = crate::ingress::receipt_key(&intent).expect("receipt");
    submission.plan.intents = vec![intent];
    let decision = commit_submission(&socket.fixture.uow, &submission, 1)
        .await
        .expect("canonical row");
    let mut message = submission.plan.sanitized_message.clone();
    message.to = Some(socket.recipient.clone().into());
    let obligation = SmRelayedAppendObligation {
        archive_positions: Vec::new(),
        dispatch_stream: None,
        key: SmIngressAppendKey {
            message_key: decision.message_key.expect("canonical key"),
            kind: SmIngressReceiptKind::from_storage(receipt.kind.to_storage()),
            semantic_identity_hash: receipt.semantic_identity_hash,
            resource: socket.recipient.clone(),
        },
        sender_bare: submission.sender.to_bare(),
        received_at: None,
    };
    (Stanza::Message(message), obligation)
}

async fn detach(socket: &mut DetachingSocket) -> waddle_xmpp::stream_management::DetachedSession {
    assert_eq!(
        cleanup_connection_shutdown(
            socket.state.as_ref(),
            &mut socket.rx,
            &mut socket.conn,
            false
        )
        .await,
        ConnectionShutdownOutcome::Detached
    );
    socket
        .sm
        .peek_session(STREAM)
        .await
        .expect("registry lookup")
        .expect("resumable snapshot")
}

async fn close_socket(socket: DetachingSocket) {
    let DetachingSocket {
        fixture,
        state,
        sm,
        conn,
        tx,
        rx,
        ..
    } = socket;
    drop((state, sm, conn, tx, rx));
    fixture.close().await;
}

fn assert_same_replay_stanza(left: &str, right: &str) {
    let left: minidom::Element = left.parse().expect("original replay stanza");
    let right: minidom::Element = right.parse().expect("reloaded replay stanza");
    assert_eq!(left, right);
}

// `$schema` stays short: the fixture appends a uuid to it for the Postgres schema
// name, and Postgres truncates identifiers at 63 bytes — a long label pushes the
// uuid off the end and makes reruns collide.

#[path = "user_actor_keyed_append.rs"]
mod user_actor_keyed_append;
