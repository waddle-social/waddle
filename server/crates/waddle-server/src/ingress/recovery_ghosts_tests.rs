//! XEP-0045 ghost users: a stalled `route_muc` row evicts the occupants pinning it.
use super::{
    build_interpret_deps, commit_submission, pass, planned_room, receipt_key, state_for,
    store_detached, Arc, CanonicalMessageRepository, Case, DeliveryProgressRepository,
    EffectReceiptRepository, IngressEffectIntent, IngressFixture, MaintenanceCursor,
    MaintenanceOutcome, MessageKey, RecoveryEnvironment, StateEnvironment, WebSocketState,
};
use crate::server::routes::websocket::tests as socket_tests;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::registry::OutboundStanza;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;

const EVICTED: &str = "muc.ghost_occupants.evicted";
const STALLED: &str = "ingress.maintenance.unrecoverable_obligations";
const STALLED_LABELS: [(&str, &str); 2] =
    [("kind", "route_muc"), ("reason", "no_durable_progress")];

/// Why one frozen occupant copy can never be taken, and whether the occupancy
/// that holds it is provably abandoned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GhostCase {
    /// No socket and no resumable session anywhere: an evictable ghost.
    Evictable,
    /// A resumable session lives in the shared durable store, so another node
    /// may still resume this occupancy.
    Resumable,
    /// A connection-registry entry for the exact full JID still exists.
    Connected,
    /// The durable resumable probe cannot answer: absence is unproven.
    ProbeFailed,
}

struct GhostFixture {
    f: IngressFixture,
    state: Arc<WebSocketState>,
    env: Arc<dyn RecoveryEnvironment>,
    cursor: MaintenanceCursor,
    key: MessageKey,
    receipt: crate::ingress::EffectReceiptKey,
    ghost: jid::FullJid,
    watcher: jid::FullJid,
    watcher_rx: tokio::sync::mpsc::Receiver<OutboundStanza>,
    /// Kept alive so the ghost's registry entry is not reaped as closed.
    _ghost_rx: Option<tokio::sync::mpsc::Receiver<OutboundStanza>>,
    /// Kept alive so the durable row written for [`GhostCase::Resumable`] stays.
    _durable_writer: Option<Arc<InMemorySmSessionRegistry>>,
}

const ROOM: &str = "recovery@muc.example.com";

impl GhostFixture {
    async fn pass(&self) {
        assert_eq!(
            pass(&self.f, &self.env, &self.cursor).await,
            MaintenanceOutcome::Complete
        );
        self.cursor.wait_for_recovery_accounting().await;
    }

    async fn occupies(&self, occupant: &jid::FullJid) -> bool {
        let actor = self
            .state
            .deps
            .protocol
            .room_registry
            .ask(GetRoom {
                room_jid: ROOM.parse().expect("room"),
            })
            .await
            .expect("registry lookup")
            .expect("local room actor");
        actor
            .ask(waddle_xmpp::muc::room_actor::GetOccupantByJid {
                jid: occupant.clone(),
            })
            .await
            .expect("occupancy probe")
            .is_some()
    }

    async fn progress(&self) -> Vec<jid::FullJid> {
        let mut tx = self.f.uow.begin().await.expect("inspect progress");
        let mut progress = DeliveryProgressRepository::load(&mut tx, self.key, &self.receipt)
            .await
            .expect("delivery progress");
        tx.commit().await.expect("read commit");
        progress.sort();
        progress
    }

    async fn terminal(&self) -> bool {
        let mut tx = self.f.uow.begin().await.expect("inspect terminal");
        let receipted = EffectReceiptRepository::contains(
            &mut tx,
            self.key,
            self.receipt.kind,
            &self.receipt.semantic_identity_hash,
        )
        .await
        .expect("aggregate receipt");
        let terminal = CanonicalMessageRepository::is_terminal(&mut tx, self.key)
            .await
            .expect("terminal");
        tx.commit().await.expect("read commit");
        assert_eq!(receipted, terminal, "the row terminalizes with its receipt");
        terminal
    }

    /// Each case must exercise the guard it names, not merely fail to evict:
    /// pin the state that guard reads before the passes run.
    async fn assert_guard_premise(&self, case: GhostCase) {
        let connected = self
            .state
            .deps
            .protocol
            .connection_registry
            .is_connected(&self.ghost);
        assert_eq!(connected, case == GhostCase::Connected);
        if case == GhostCase::ProbeFailed {
            // The durable store is still readable here; the pass that follows
            // hides it, and only then is the probe expected to fail.
            return;
        }
        let probe = self
            .state
            .deps
            .protocol
            .sm_session_registry
            .probe_resumable_session_for_full_jid(&self.ghost)
            .await;
        let expected = if case == GhostCase::Resumable {
            waddle_xmpp::stream_management::ResumableSessionProbe::Present
        } else {
            waddle_xmpp::stream_management::ResumableSessionProbe::Absent
        };
        assert!(
            matches!(probe, ref actual if std::mem::discriminant(actual) == std::mem::discriminant(&expected)),
            "resumable probe premise"
        );
    }

    /// The XEP-0045 status codes the remaining occupant's §7.14 unavailable
    /// presence for the ghost carried, or `None` if no such presence arrived.
    fn watcher_leave_status_codes(&mut self) -> Option<Vec<String>> {
        let nick = self
            .ghost
            .node()
            .expect("ghost node")
            .to_string()
            .to_string();
        let from: jid::Jid = format!("{ROOM}/{nick}").parse().expect("room nick");
        std::iter::from_fn(|| self.watcher_rx.try_recv().ok()).find_map(|outbound| {
            let waddle_xmpp::Stanza::Presence(presence) = &outbound.stanza else {
                return None;
            };
            if presence.from.as_ref() != Some(&from)
                || presence.type_ != xmpp_parsers::presence::Type::Unavailable
            {
                return None;
            }
            let x = presence
                .payloads
                .iter()
                .find(|payload| payload.is("x", waddle_xmpp::muc::presence::NS_MUC_USER))?;
            Some(
                x.children()
                    .filter(|child| child.is("status", waddle_xmpp::muc::presence::NS_MUC_USER))
                    .filter_map(|child| child.attr("code").map(str::to_owned))
                    .collect(),
            )
        })
    }
}
