//! W1.6c characterization (#2046): XEP-0198 resume and the XEP-0045 join burst.
//!
//! Pins what a WebSocket client observes today, on the local (single-process)
//! route, so the Wave 2 connection-actor slices change it only deliberately:
//!
//! - XEP-0045 §7.1 / §7.2.2: the join burst (occupant presence, self-presence,
//!   subject; no discussion history) is written before a live room message,
//!   including one queued while the burst is still unwritten.
//! - XEP-0198 §5: a resume after transport loss reports the inbound `h`,
//!   re-sends exactly the unacknowledged tail, and keeps both counters
//!   running. The replayed copies carry a XEP-0203 `<delay/>` with their
//!   original receipt time: Waddle policy (#1178), not a §5 requirement.
//! - XEP-0198 §5 with a peer delivering throughout the resume: every replayed
//!   frame precedes every live frame, in send order, exactly once.
//! - Detach with an unacknowledged ingress frame: the durable session retains
//!   it keyed by the ingress claim it was written with, and replays it; a
//!   canonical-read outage at detach changes neither.
//!
//! Tests in the `seams` module need the `test-support` feature: they arm the
//! deterministic seams in `server/routes/websocket/characterization_seams.rs`
//! through the spawned server's environment, and the hold tests assert from
//! the seam's events file that the hold actually engaged. Everything else
//! runs on default features.

#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use std::time::Duration;

use jid::{BareJid, FullJid};
use minidom::Element;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::sm_persistence::DatabaseSmPersistence;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::ingress::IngressEffectKind;
use waddle_xmpp::muc::presence::{NS_MUC, NS_MUC_USER};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    PersistedIngressAppend, PersistedSession, PersistedUnackedStanza, SmPersistenceStorage,
};
use waddle_xmpp::stream_management::SM_NS;
use waddle_xmpp::xep::xep0203::NS_DELAY;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Id, Lang, Message, MessageType};
use xmpp_parsers::ns::JABBER_CLIENT;
use xmpp_parsers::ping::Ping;
use xmpp_parsers::presence::{Presence, Type as PresenceType};

const DOMAIN: &str = "localhost";
const ALICE: (&str, &str) = ("alice", "characterization-resume-alice");
const BOB: (&str, &str) = ("bob", "characterization-resume-bob");
const ACCOUNTS: &[(&str, &str)] = &[ALICE, BOB];
/// Self-presence status code (XEP-0045 §7.2.2).
const SELF_PRESENCE_STATUS: &str = "110";

// ---------------------------------------------------------------------------
// Wire helpers
// ---------------------------------------------------------------------------

async fn send(client: &mut WsXmppClient, element: Element) {
    let mut bytes = Vec::new();
    element.write_to(&mut bytes).expect("serialize XML");
    client
        .send(&String::from_utf8(bytes).expect("XML UTF-8"))
        .await
        .expect("send XML");
}

async fn recv_element(client: &mut WsXmppClient) -> Element {
    client
        .recv()
        .await
        .expect("server frame")
        .parse()
        .expect("server XML")
}

/// The next frame that is not a server-initiated XEP-0198 `<r/>`; the server
/// may request an ack at any batch boundary, which is not what these pin.
async fn recv_skipping_ack_requests(client: &mut WsXmppClient) -> Element {
    loop {
        let element = recv_element(client).await;
        if !element.is("r", SM_NS) {
            return element;
        }
    }
}

async fn connect(server: &TestServer, account: (&str, &str), resource: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, account.0, account.1, resource)
        .await
        .expect("connect, authenticate and bind")
}

async fn connect_owner(server: &TestServer) -> WsXmppClient {
    // The fixed `admin` account is a server owner, so it may create rooms.
    WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "admin",
        server.fixed_account_password(),
        "owner",
    )
    .await
    .expect("room owner connects")
}

fn bound_jid(client: &WsXmppClient) -> FullJid {
    client
        .full_jid
        .as_deref()
        .expect("bound JID")
        .parse()
        .expect("full JID")
}

fn persistent_database_url(directory: &tempfile::TempDir) -> String {
    format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("characterization.db").display()
    )
}

async fn send_chat(client: &mut WsXmppClient, to: &FullJid, id: &str) {
    let mut message = Message::new(Some(to.clone().into()));
    message.id = Some(Id(id.to_owned()));
    message.type_ = MessageType::Chat;
    message.bodies.insert(Lang::new(), id.to_owned());
    send(client, message.into()).await;
}

async fn receive_chat(client: &mut WsXmppClient, id: &str) -> Element {
    let frame = client
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.is("message", JABBER_CLIENT) && element.attr("id") == Some(id)
            })
        })
        .await
        .expect("routed chat message");
    frame.parse().expect("message XML")
}

async fn ping(client: &mut WsXmppClient, id: &str) {
    send(client, Iq::from_get(id, Ping).into()).await;
    let result: Element = client
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.is("iq", JABBER_CLIENT) && element.attr("id") == Some(id)
            })
        })
        .await
        .expect("ping result")
        .parse()
        .expect("ping XML");
    assert_eq!(result.attr("type"), Some("result"));
}

// ---------------------------------------------------------------------------
// XEP-0198 helpers
// ---------------------------------------------------------------------------

fn sm_enable_resumption() -> Element {
    Element::builder("enable", SM_NS)
        .attr(minidom::rxml::xml_ncname!("resume").to_owned(), "true")
        .build()
}

fn sm_ack(handled: u32) -> Element {
    Element::builder("a", SM_NS)
        .attr(
            minidom::rxml::xml_ncname!("h").to_owned(),
            handled.to_string(),
        )
        .build()
}

fn sm_request() -> Element {
    Element::builder("r", SM_NS).build()
}

fn sm_resume(stream: &SmSessionId, handled: u32) -> Element {
    Element::builder("resume", SM_NS)
        .attr(
            minidom::rxml::xml_ncname!("previd").to_owned(),
            stream.as_str(),
        )
        .attr(
            minidom::rxml::xml_ncname!("h").to_owned(),
            handled.to_string(),
        )
        .build()
}

async fn enable_resumption(client: &mut WsXmppClient) -> SmSessionId {
    send(client, sm_enable_resumption()).await;
    let enabled = recv_element(client).await;
    assert!(enabled.is("enabled", SM_NS), "enable response: {enabled:?}");
    assert!(matches!(enabled.attr("resume"), Some("true" | "1")));
    SmSessionId::new(enabled.attr("id").expect("resumable stream ID"))
}

async fn send_ack(client: &mut WsXmppClient, handled: u32) {
    send(client, sm_ack(handled)).await;
}

/// `<r/>` → the server's handled-inbound count. The reply is also a barrier:
/// every earlier frame on this stream has been processed.
async fn server_handled(client: &mut WsXmppClient) -> u32 {
    send(client, sm_request()).await;
    let ack = recv_skipping_ack_requests(client).await;
    assert!(ack.is("a", SM_NS), "expected <a/> after <r/>, got {ack:?}");
    ack.attr("h")
        .expect("h attribute")
        .parse()
        .expect("h is a u32")
}

async fn resume(client: &mut WsXmppClient, stream: &SmSessionId, handled: u32) -> Element {
    send(client, sm_resume(stream, handled)).await;
    recv_element(client).await
}

async fn authenticate_without_bind(server: &TestServer, account: (&str, &str)) -> WsXmppClient {
    let mut client = WsXmppClient::connect(&server.ws_url())
        .await
        .expect("replacement transport");
    client
        .authenticate(DOMAIN, account.0, account.1)
        .await
        .expect("authenticate before resume");
    client
}

/// Polls durable storage for the detached snapshot. Transport loss has no
/// wire-visible completion, so the stored row is the barrier; the timeout
/// only detects a detach that never happens.
///
/// Sound only while the detach store is the sole writer of an `sm_sessions`
/// row and writes the snapshot and its keyed `sm_ingress_appends` in one
/// transaction (`store_session_atomic_with_principal_and_ingress_appends`).
/// F1b adds an enable-time `EnablingLive` row and live checkpoints; it must
/// change this barrier to wait for the detached lifecycle state, or the
/// append assertions below could read before the detach commits.
async fn wait_for_detached(
    storage: &DatabaseSmPersistence,
    stream: &SmSessionId,
) -> PersistedSession {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(session) = storage.get_session(stream).await.expect("read session") {
                return session;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transport loss persists the detached session")
}

/// The XEP-0203 `from` of the server's replay stamp, if the frame has one.
fn replay_delay_from(element: &Element) -> Option<&str> {
    element
        .get_child("delay", NS_DELAY)
        .map(|delay| delay.attr("from").expect("delay from"))
}

// ---------------------------------------------------------------------------
// XEP-0045 helpers
// ---------------------------------------------------------------------------

fn join_presence(occupant: &FullJid) -> Element {
    let mut presence = Presence::new(PresenceType::None);
    presence.to = Some(occupant.clone().into());
    presence
        .payloads
        .push(Element::builder("x", NS_MUC).build());
    presence.into()
}

fn groupchat(room: &BareJid, body: &str) -> Element {
    let mut message = Message::new(Some(room.clone().into()));
    message.type_ = MessageType::Groupchat;
    message.id = Some(Id(body.to_owned()));
    message.bodies.insert(Lang::new(), body.to_owned());
    message.into()
}

fn body(element: &Element) -> Option<String> {
    element.get_child("body", JABBER_CLIENT).map(Element::text)
}

fn is_groupchat_with_body(element: &Element, expected: &str) -> bool {
    element.is("message", JABBER_CLIENT)
        && element.attr("type") == Some("groupchat")
        && body(element).as_deref() == Some(expected)
}

fn muc_status_codes(presence: &Element) -> Vec<String> {
    presence
        .get_child("x", NS_MUC_USER)
        .map(|x| {
            x.children()
                .filter(|child| child.is("status", NS_MUC_USER))
                .filter_map(|status| status.attr("code").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Joins `occupant` and drains the burst through the subject (its last frame).
async fn join(client: &mut WsXmppClient, occupant: &FullJid) {
    send(client, join_presence(occupant)).await;
    client
        .recv_until(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.is("message", JABBER_CLIENT)
                    && element.get_child("subject", JABBER_CLIENT).is_some()
            })
        })
        .await
        .expect("join burst completes");
}

/// XEP-0045 §7.1 order of events, observed by `bob` joining a room in which
/// the owner already sits and has already spoken:
///
/// 1. presence from the existing occupant, 2. self-presence (status 110),
/// 3. no discussion history (§7.2.13 history is a MAY; Waddle sends none, so
///    the owner's earlier message never reaches the joiner), 4. the subject
///    (§7.2.15; the never-set form is an empty `<subject/>` from the room),
/// 5. then live messages — here one the owner sends only after it has seen
///    bob's join presence, i.e. while bob's own burst may still be unwritten.
async fn join_burst_then_live(server: &TestServer) {
    let room: BareJid = "burst-order@muc.localhost".parse().expect("room JID");
    let owner_occupant = room.with_resource_str("owner").expect("owner occupant");
    let bob_occupant = room.with_resource_str("bob").expect("bob occupant");
    let mut owner = connect_owner(server).await;
    join(&mut owner, &owner_occupant).await;
    waddle_ws_test_support::iq::unlock_created_room(&mut owner, room.as_str()).await;
    send(&mut owner, groupchat(&room, "before-join")).await;
    owner
        .recv_matching(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| is_groupchat_with_body(&element, "before-join"))
        })
        .await
        .expect("the room reflected the pre-join message");

    let mut bob = connect(server, BOB, "phone").await;
    send(&mut bob, join_presence(&bob_occupant)).await;
    // The owner learns of the join inside bob's join handler, before bob's
    // burst is written: sending now races the live message against it.
    owner
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.is("presence", JABBER_CLIENT)
                    && element.attr("from") == Some(bob_occupant.to_string().as_str())
            })
        })
        .await
        .expect("owner observes bob's join presence");
    send(&mut owner, groupchat(&room, "live-after-join")).await;

    let mut frames = Vec::new();
    loop {
        let element = recv_element(&mut bob).await;
        let done = is_groupchat_with_body(&element, "live-after-join");
        frames.push(element);
        if done {
            break;
        }
    }
    let [occupant, self_presence, subject, live] = frames.as_slice() else {
        panic!("expected exactly burst(3) + live(1) frames, got {frames:#?}");
    };
    for (presence, from, is_self) in [
        (occupant, &owner_occupant, false),
        (self_presence, &bob_occupant, true),
    ] {
        assert!(presence.is("presence", JABBER_CLIENT), "{presence:?}");
        assert_eq!(presence.attr("type"), None, "available: {presence:?}");
        assert_eq!(presence.attr("from"), Some(from.to_string().as_str()));
        assert!(
            presence.get_child("x", NS_MUC_USER).is_some(),
            "{presence:?}"
        );
        assert_eq!(
            muc_status_codes(presence)
                .iter()
                .any(|code| code == SELF_PRESENCE_STATUS),
            is_self,
            "status 110 only on self-presence: {presence:?}"
        );
    }
    assert!(subject.is("message", JABBER_CLIENT), "{subject:?}");
    assert_eq!(subject.attr("type"), Some("groupchat"));
    assert_eq!(subject.attr("from"), Some(room.to_string().as_str()));
    let subject_text = subject
        .get_child("subject", JABBER_CLIENT)
        .expect("subject element");
    assert_eq!(subject_text.text(), "", "never-set subject is empty");
    assert_eq!(body(subject), None, "the subject frame carries no history");
    assert_eq!(live.attr("from"), Some(owner_occupant.to_string().as_str()));
    assert_eq!(replay_delay_from(live), None, "live, not history: {live:?}");
    bob.close().await.expect("bob closes");
    owner.close().await.expect("owner closes");
}

#[tokio::test]
async fn muc_join_burst_orders_presence_self_presence_subject_before_live_without_history() {
    let server = TestServer::start_with_extra_accounts(ACCOUNTS);
    join_burst_then_live(&server).await;
}

// ---------------------------------------------------------------------------
// XEP-0198 resume after transport loss
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Detach with an unacknowledged ingress frame
// ---------------------------------------------------------------------------

struct DetachedIngressFrame {
    /// The session's retained frames (`sm_unacked`), read before resume.
    frames: Vec<PersistedUnackedStanza>,
    /// `sm_ingress_appends` rows at the frame's replay slot, read before resume.
    appends: Vec<PersistedIngressAppend>,
    bob_jid: FullJid,
}

/// The detached session retains the unacknowledged frame at sequence 1 with
/// exactly one ingress claim: bob's resource, the direct-route effect, and a
/// message key that names a canonical ingress row. The durable authority
/// keeps that claim on the frame, so it writes no `sm_ingress_appends` proof
/// for its own sessions.
async fn assert_frame_keyed_by_its_ingress_claim(
    detached: &DetachedIngressFrame,
    database_url: &str,
) {
    let [frame] = detached.frames.as_slice() else {
        panic!("expected one retained frame, got {:#?}", detached.frames);
    };
    assert_eq!(frame.sequence, 1);
    let payload: Element = frame.stanza.wire().parse().expect("retained frame XML");
    assert_eq!(payload.attr("id"), Some("unacked-ingress"));
    let Some([claim]) = frame.provenance.claims() else {
        panic!("expected one ingress claim, got {:#?}", frame.provenance);
    };
    assert_eq!(claim.resource, detached.bob_jid);
    assert_eq!(
        claim.kind.to_storage(),
        IngressEffectKind::RouteDirect.storage_tag()
    );
    let db = Database::from_config(
        "characterization inspection",
        &DatabaseConfig::new(DatabaseDriver::Sqlite, database_url.to_owned()),
    )
    .await
    .expect("inspection database");
    let guard = db.guard().await.expect("inspection connection");
    let mut rows = guard
        .query(
            "SELECT COUNT(*) FROM ingress_messages WHERE message_key = ?",
            waddle_server::db_params![claim.message_key.to_storage().to_string()],
        )
        .await
        .expect("canonical row by message key");
    let canonical: i64 = rows
        .next()
        .await
        .expect("canonical count row")
        .expect("one row")
        .get(0)
        .expect("canonical count");
    assert_eq!(canonical, 1, "the claim names the canonical ingress row");
    assert_eq!(
        detached.appends,
        Vec::new(),
        "the durable authority keeps the claim on the frame, not in sm_ingress_appends"
    );
}

#[cfg(feature = "test-support")]
mod seams {
    //! Deterministic interleavings and faults through the test-support seams.
    //! Every test here needs `--features test-support`.

    use super::*;

    const HOLD_BATCH_KIND_ENV: &str = "WADDLE_TEST_SEAM_HOLD_BATCH_KIND";
    const HOLD_BATCH_ACCOUNT_ENV: &str = "WADDLE_TEST_SEAM_HOLD_BATCH_ACCOUNT";
    const EVENTS_FILE_ENV: &str = "WADDLE_TEST_SEAM_EVENTS_FILE";
    const DETACH_CANONICAL_READ_ENV: &str = "WADDLE_TEST_SEAM_DETACH_CANONICAL_READ";
    const BOB_BARE: &str = "bob@localhost";
    const BOB_PHONE: &str = "bob@localhost/phone";
    /// Failure detector for the concurrent peer; it stops long before this.
    const PEER_MESSAGE_LIMIT: u32 = 2_000;
    const PEER_SENTINEL_ID: &str = "peer-delivery-sentinel";

    /// The hold seam's events file, in a directory the caller keeps alive.
    fn events_file(directory: &tempfile::TempDir) -> std::path::PathBuf {
        directory.path().join("seam-events")
    }

    /// The hold seam engaged exactly once, for bob's stream and `kind`, and
    /// was released by a stanza queued on that connection. A hold that never
    /// engages (missing entry, unbound stream, moved call site) records
    /// `not-held` or nothing, and fails here instead of passing as the
    /// seam-free interleaving.
    fn assert_held_once_then_released(events: &std::path::Path, kind: &str) {
        let recorded = std::fs::read_to_string(events).unwrap_or_default();
        let bob: FullJid = BOB_PHONE.parse().expect("bob's full JID");
        let parsed: Vec<(&str, &str, Option<FullJid>)> = recorded
            .lines()
            .map(|line| {
                let mut fields = line.split(' ');
                let event = fields.next().expect("event field");
                let batch = fields.next().expect("kind field");
                let jid = fields.next().expect("jid field").parse().ok();
                assert_eq!(fields.next(), None, "three fields: {line:?}");
                (event, batch, jid)
            })
            .collect();
        assert_eq!(
            parsed,
            vec![
                ("held", kind, Some(bob.clone())),
                ("released", kind, Some(bob)),
            ],
            "seam events: {recorded:?}"
        );
    }

    /// The live room message is queued on bob's connection while the seam
    /// holds bob's written-inline join burst; bob still sees the full burst
    /// first. Today's ordering comes from the inline handler write
    /// (`connection.rs` inbound arm) preceding the next outbound drain.
    /// `join_burst_then_live` admits no frame between the subject and the
    /// live message, so the stanza that released the hold was that message.
    #[tokio::test]
    async fn muc_live_message_queued_during_join_burst_is_written_after_subject() {
        let directory = tempfile::tempdir().expect("seam events directory");
        let events = events_file(&directory);
        let server = TestServer::start_with_extra_envs(
            ACCOUNTS,
            &[
                (HOLD_BATCH_KIND_ENV, "muc-join"),
                (HOLD_BATCH_ACCOUNT_ENV, BOB_BARE),
                (EVENTS_FILE_ENV, events.to_str().expect("UTF-8 temp path")),
            ],
        );
        join_burst_then_live(&server).await;
        assert_held_once_then_released(&events, "muc-join");
    }

    fn peer_message_id(sequence: u32) -> String {
        format!("peer-{sequence}")
    }

    /// Keep every frame through a distinct message sent on the peer's same
    /// delivery lane. Seeing the last data ID alone would miss a duplicate or
    /// late replay queued behind it; a ping on bob's inbound stream does not
    /// drain that outbound lane either.
    #[derive(Debug, Default)]
    struct PeerDeliveryTranscript {
        received: Vec<(String, bool)>,
    }

    impl PeerDeliveryTranscript {
        fn record(&mut self, element: &Element) -> Result<bool, &'static str> {
            if !element.is("message", JABBER_CLIENT) {
                return Err("only peer messages may follow <resumed/>");
            }
            let id = element.attr("id").ok_or("peer message needs an ID")?;
            let replayed = match element.get_child("delay", NS_DELAY) {
                Some(delay) if delay.attr("from") == Some(DOMAIN) => true,
                Some(_) => return Err("replay stamp must identify this server"),
                None => false,
            };
            self.received.push((id.to_owned(), replayed));
            Ok(id == PEER_SENTINEL_ID)
        }

        fn verify(&self, last_sent: u32) -> Result<(), &'static str> {
            let Some(((id, replayed), data)) = self.received.split_last() else {
                return Err("missing delivery sentinel");
            };
            if id != PEER_SENTINEL_ID || *replayed {
                return Err("the transcript must end with the live delivery sentinel");
            }
            let first_live = data
                .iter()
                .position(|(_, replayed)| !replayed)
                .ok_or("a live data frame must follow the replay")?;
            if first_live < 3 {
                return Err("m1–m3 must be replayed");
            }
            if data[first_live..].iter().any(|(_, replayed)| *replayed) {
                return Err("no replayed frame may follow the first live one");
            }
            let ids: Vec<&str> = data.iter().map(|(id, _)| id.as_str()).collect();
            let expected: Vec<String> = (1..=last_sent).map(peer_message_id).collect();
            if ids != expected {
                return Err("every data ID must arrive exactly once, in send order");
            }
            Ok(())
        }
    }

    /// Exercise the same recording/termination path as the wire test, with a
    /// deterministic transcript that would fool a collector stopping at peer-5.
    fn mutated_peer_transcript(
        extra_before_sentinel: Option<(u32, bool)>,
    ) -> PeerDeliveryTranscript {
        let mut frames: Vec<(String, bool)> = (1..=5)
            .map(|sequence| (peer_message_id(sequence), sequence <= 3))
            .collect();
        if let Some((sequence, replayed)) = extra_before_sentinel {
            frames.push((peer_message_id(sequence), replayed));
        }
        frames.push((PEER_SENTINEL_ID.to_owned(), false));
        let mut transcript = PeerDeliveryTranscript::default();
        for (id, replayed) in frames {
            let mut message = Message::new(None);
            message.id = Some(Id(id));
            message.type_ = MessageType::Chat;
            if replayed {
                message.payloads.push(
                    Element::builder("delay", NS_DELAY)
                        .attr(minidom::rxml::xml_ncname!("from").to_owned(), DOMAIN)
                        .attr(
                            minidom::rxml::xml_ncname!("stamp").to_owned(),
                            "2026-10-31T00:00:00Z",
                        )
                        .build(),
                );
            }
            if transcript.record(&message.into()).expect("peer message") {
                break;
            }
        }
        transcript
    }

    #[test]
    fn peer_delivery_oracle_accepts_complete_replay_then_live_transcript() {
        assert_eq!(mutated_peer_transcript(None).verify(5), Ok(()));
    }

    #[test]
    fn peer_delivery_oracle_rejects_duplicate_final_data_before_sentinel() {
        assert_eq!(
            mutated_peer_transcript(Some((5, false))).verify(5),
            Err("every data ID must arrive exactly once, in send order")
        );
    }

    #[test]
    fn peer_delivery_oracle_rejects_replay_after_final_data_before_sentinel() {
        assert_eq!(
            mutated_peer_transcript(Some((3, true))).verify(5),
            Err("no replayed frame may follow the first live one")
        );
    }
}
