//! Room observer storage of a server that hosts several tenants: two tenants
//! that run the same observer plugin each have an observer row of their own,
//! and a generation change, a due-work scan or a subscription check of one
//! never reaches the rooms of the other (umbrella #2927).
//!
//! The tenant of an observer is the MUC service of its rooms, which the room
//! JID itself names, so storage needs no payload or request field to tell
//! them apart.

use chrono::Utc;
use jid::{BareJid, DomainPart};
use waddle_extensions::{
    ConfiguredRoomObserver, ObservationGeneration, PluginId, RoomObservationScope,
    RoomObservationSubscription, Sha256Digest,
};
use waddle_server::config::LineageConfig;
use waddle_server::db::Database;
use waddle_server::ingress_uow::{
    initialize_room_observations, CanonicalMessageRepository, CapturedRoomSource,
    EffectIntentRepository, IngressUnitOfWork, RoomObservationRepository as Repo,
};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, SemanticDigest};
use waddle_xmpp_core::xep0359::{add_origin_id, add_stanza_id, StanzaId};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

const MUC_A: &str = "muc.a.test";
const MUC_B: &str = "muc.b.test";
const ROOM_A: &str = "general@muc.a.test";
const ROOM_B: &str = "general@muc.b.test";

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("jid")
}

fn muc(raw: &str) -> DomainPart {
    raw.parse().expect("domain")
}

/// The one observer plugin both tenants run, hosting every room of its
/// tenant, at `generation` with an identity derived from `identity_byte`.
fn observer(generation: u64, identity_byte: char) -> ConfiguredRoomObserver {
    ConfiguredRoomObserver {
        plugin: PluginId::try_new("shared-observer").expect("plugin"),
        generation: ObservationGeneration::try_new(generation).expect("generation"),
        identity: Sha256Digest::try_new(identity_byte.to_string().repeat(64)).expect("identity"),
        scope: RoomObservationScope::AllHostedRooms,
        max_concurrent: 1,
    }
}

fn subscription(obs: &ConfiguredRoomObserver, room: &str) -> RoomObservationSubscription {
    RoomObservationSubscription {
        plugin: obs.plugin.clone(),
        generation: obs.generation,
        identity: obs.identity.clone(),
        room: jid(room),
    }
}

async fn setup() -> (Database, IngressUnitOfWork) {
    let db = Database::in_memory("tenant_room_observer_storage")
        .await
        .expect("in-memory database");
    initialize_room_observations(&db).await.expect("schema");
    let uow = IngressUnitOfWork::open(db.clone(), LineageConfig::default()).expect("uow");
    (db, uow)
}

async fn sync(uow: &IngressUnitOfWork, muc_domain: &str, obs: &ConfiguredRoomObserver, now: i64) {
    let mut tx = uow.begin().await.expect("begin sync");
    Repo::sync_configured(&mut tx, &muc(muc_domain), std::slice::from_ref(obs), now)
        .await
        .expect("sync observer");
    tx.commit().await.expect("commit sync");
}

/// Capture one message of `room` that `obs` observes.
async fn capture(uow: &IngressUnitOfWork, obs: &ConfiguredRoomObserver, room: &str, now: i64) {
    let room = jid(room);
    let sender = jid("author@example.org");
    let occupant: jid::FullJid = format!("{room}/author").parse().expect("occupant");
    let mut message = Message::new(Some(room.clone().into()));
    message.from = Some(occupant.clone().into());
    message.type_ = MessageType::Groupchat;
    message.id = Some(Id("wire-1".to_owned()));
    message.bodies.insert(Lang::new(), "hello room".to_owned());
    add_stanza_id(
        &mut message,
        &StanzaId::new("stanza-1", room.clone().into()),
    );
    add_origin_id(&mut message, "origin-1");
    let intent = IngressEffectIntent::RoomObserver {
        room: room.clone(),
        requester: sender.clone(),
        sender: occupant,
        plugin: obs.plugin.clone(),
        generation: obs.generation,
        identity: obs.identity.clone(),
        correction_target: None,
    };
    let key = MessageKey::new();
    let mut tx = uow.begin().await.expect("begin capture");
    CanonicalMessageRepository::record_message(
        &mut tx,
        key,
        &SemanticDigest::from_storage(1, [7; 32]).expect("digest"),
        None,
    )
    .await
    .expect("canonical");
    EffectIntentRepository::reconcile(&mut tx, key, std::slice::from_ref(&intent), false)
        .await
        .expect("reconcile");
    Repo::capture(
        &mut tx,
        CapturedRoomSource {
            key,
            room: &room,
            message: &message,
            sender: &sender,
            intents: &[intent],
            observed_at: chrono::DateTime::from_timestamp_millis(now).expect("timestamp"),
            correction_target: None,
        },
    )
    .await
    .expect("capture");
    tx.commit().await.expect("commit capture");
}

async fn first_row(db: &Database, query: &str) -> waddle_server::db::Row {
    let conn = db.guard().await.expect("connection");
    let mut rows = conn.query(query, ()).await.expect("query");
    rows.next().await.expect("next").expect("row")
}

async fn integer(db: &Database, query: &str) -> i64 {
    first_row(db, query).await.get::<i64>(0).expect("integer")
}

async fn work_status(db: &Database, room: &str) -> String {
    first_row(
        db,
        &format!("SELECT status FROM extension_room_observation_work WHERE room_jid = '{room}'"),
    )
    .await
    .get::<String>(0)
    .expect("status")
}

/// Both tenants run the same plugin at generation 1, each with a message
/// waiting in its own room.
async fn two_tenants_with_pending_work() -> (Database, IngressUnitOfWork, i64) {
    let (db, uow) = setup().await;
    let now = Utc::now().timestamp_millis();
    let obs = observer(1, 'a');
    sync(&uow, MUC_A, &obs, now).await;
    sync(&uow, MUC_B, &obs, now).await;
    capture(&uow, &obs, ROOM_A, now).await;
    capture(&uow, &obs, ROOM_B, now).await;
    (db, uow, now)
}

#[tokio::test]
async fn each_tenant_has_an_observer_row_of_its_own() {
    let (db, uow, now) = two_tenants_with_pending_work().await;
    assert_eq!(
        integer(&db, "SELECT COUNT(*) FROM extension_room_observers").await,
        2
    );
    // One tenant moving to a newer generation leaves the other's row alone.
    sync(&uow, MUC_B, &observer(2, 'b'), now + 1).await;
    for (muc_domain, generation) in [(MUC_A, 1), (MUC_B, 2)] {
        assert_eq!(
            integer(
                &db,
                &format!(
                    "SELECT generation FROM extension_room_observers WHERE muc_domain = '{muc_domain}'"
                )
            )
            .await,
            generation,
            "{muc_domain}"
        );
    }
}

#[tokio::test]
async fn a_generation_change_of_one_tenant_leaves_the_other_tenants_work_pending() {
    let (db, uow, now) = two_tenants_with_pending_work().await;
    assert_eq!(work_status(&db, ROOM_A).await, "pending");
    assert_eq!(work_status(&db, ROOM_B).await, "pending");

    // Tenant B moves its observer to generation 2: its own pending work of
    // generation 1 is stale, tenant A's is not.
    sync(&uow, MUC_B, &observer(2, 'b'), now + 1).await;
    assert_eq!(work_status(&db, ROOM_B).await, "stale");
    assert_eq!(work_status(&db, ROOM_A).await, "pending");

    // Tenant A's observer still claims its work; tenant B's old generation
    // claims nothing.
    let mut tx = uow.begin().await.expect("begin claim");
    let claimed = Repo::claim(&mut tx, &subscription(&observer(1, 'a'), ROOM_A), now + 2)
        .await
        .expect("claim A");
    assert!(claimed.is_some(), "tenant A's observer lost its work");
    let stale = Repo::claim(&mut tx, &subscription(&observer(1, 'a'), ROOM_B), now + 2)
        .await
        .expect("claim B");
    assert!(stale.is_none(), "tenant B's old generation still claims");
    tx.commit().await.expect("commit claims");
}

#[tokio::test]
async fn an_observer_is_active_only_for_the_rooms_of_its_own_tenant() {
    let (_db, uow) = setup().await;
    let now = Utc::now().timestamp_millis();
    // Only tenant A runs the plugin.
    sync(&uow, MUC_A, &observer(1, 'a'), now).await;
    capture(&uow, &observer(1, 'a'), ROOM_A, now).await;
    capture(&uow, &observer(1, 'a'), ROOM_B, now).await;

    // A subscription of tenant B's room finds no observer of tenant B, so it
    // claims nothing even though the plugin, generation and identity match
    // tenant A's observer.
    let mut tx = uow.begin().await.expect("begin claim");
    assert!(
        Repo::claim(&mut tx, &subscription(&observer(1, 'a'), ROOM_B), now + 1)
            .await
            .expect("claim B")
            .is_none(),
        "an observer of tenant A served a room of tenant B"
    );
    assert!(
        Repo::claim(&mut tx, &subscription(&observer(1, 'a'), ROOM_A), now + 1)
            .await
            .expect("claim A")
            .is_some()
    );
    tx.commit().await.expect("commit claims");
}

#[tokio::test]
async fn due_rooms_are_those_of_the_observers_own_tenant() {
    let (_db, uow, now) = two_tenants_with_pending_work().await;
    let obs = observer(1, 'a');
    let mut tx = uow.begin().await.expect("begin scan");
    let due_a = Repo::due_rooms(&mut tx, &muc(MUC_A), &obs, None, now + 1, 16)
        .await
        .expect("due A");
    let due_b = Repo::due_rooms(&mut tx, &muc(MUC_B), &obs, None, now + 1, 16)
        .await
        .expect("due B");
    tx.commit().await.expect("commit scan");
    assert_eq!(due_a, vec![jid(ROOM_A)]);
    assert_eq!(due_b, vec![jid(ROOM_B)]);
}

/// A database provisioned when observers were keyed by plugin alone is
/// upgraded in place, not refused: its tenant-less rows are dropped (the
/// startup sync rebuilds them per tenant) and the table gains the tenant key.
#[tokio::test]
async fn a_database_with_the_plugin_keyed_table_is_upgraded_in_place() {
    let (db, uow) = setup().await;
    {
        let conn = db.guard().await.expect("connection");
        conn.execute("DROP TABLE extension_room_observers", ())
            .await
            .expect("drop");
        conn.execute(
            "CREATE TABLE extension_room_observers (plugin_id TEXT PRIMARY KEY, generation BIGINT NOT NULL, identity TEXT NOT NULL, scope_json TEXT NOT NULL, max_concurrent BIGINT NOT NULL)",
            (),
        )
        .await
        .expect("old table");
        conn.execute(
            "INSERT INTO extension_room_observers VALUES ('shared-observer', 1, 'x', '\"AllHostedRooms\"', 1)",
            (),
        )
        .await
        .expect("old row");
    }
    initialize_room_observations(&db).await.expect("upgrade");
    assert_eq!(
        integer(&db, "SELECT COUNT(*) FROM extension_room_observers").await,
        0
    );
    sync(
        &uow,
        MUC_A,
        &observer(1, 'a'),
        Utc::now().timestamp_millis(),
    )
    .await;
    assert_eq!(
        integer(
            &db,
            "SELECT COUNT(*) FROM extension_room_observers WHERE muc_domain = 'muc.a.test'"
        )
        .await,
        1
    );
}
