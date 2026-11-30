//! XEP-0357 / Web Push lifecycle integration tests for the
//! `waddle-server` side of PR-D1.
//!
//! Unit tests for the sealing primitives + env-var parsing live in
//! `src/push_service/vapid_storage.rs`. This file exercises the
//! `VapidStorage::load_or_provision` boot path end-to-end against an
//! in-memory database — fresh generation, persisted reuse, env-var
//! bootstrap without process environment mutation, and the AAD-kid binding that
//! makes a sealed blob inseparable from the `kid` it was sealed against
//! (the AAD includes `label || kid`, so cross-row blob swaps fail the
//! GCM tag check). `kid` is the table's primary key — there is no
//! autoincrement `id` column.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use std::env;
use std::process::Command;
use waddle_server::db::Database;
use waddle_server::push_service::vapid_storage::VapidStorage;
use waddle_xmpp::push::types::{VapidDbWriteStage, VapidLoadError};

const ROOT_KEY: &[u8] = b"vapid-test-root-key-32-bytes-min";
const VAPID_ENV_VAR: &str = "WADDLE_VAPID_PRIVATE_KEY";

async fn fresh_db(name: &str) -> Database {
    Database::in_memory(name).await.expect("fresh in-memory db")
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn opted_in_reply_publishes_only_the_reply_text_in_the_summary() {
    use jid::BareJid;
    use minidom::Element;
    use waddle_server::notification_activity::NoopActivityReader;
    use waddle_server::notification_outbox::{
        DrainBatch, DrainScope, NoopDndReader, NoopRoomPolicy, NotificationDrainDeps,
        NotificationOutboxPublishOutcome, NotificationOutboxStore,
    };
    use waddle_server::notification_settings_projection::{
        ConversationKind, NotificationSettingsProjection, NotificationSettingsProjectionStore,
        NotificationSettingsSource,
    };
    use waddle_server::pubsub::DatabasePubSubStorage;
    use waddle_server::push_registrations::DatabasePushRegistrationStore;
    use waddle_server::push_service::{
        DatabasePushServiceStore, PushDevicePlatform, PushDeviceRegistration,
    };
    use waddle_server::test_support::direct_notification_candidate_from_envelope_for_test;
    use waddle_xmpp::inbox::storage::InMemoryInboxStorage;
    use waddle_xmpp::push::{InMemoryPushStore, PushSubscription, PushSubscriptionStore};
    use waddle_xmpp::xep::xep0191::InMemoryBlockingStorage;
    use waddle_xmpp::xep::xep0428::{set_fallback_payloads, FallbackIndication};
    use waddle_xmpp::xep::xep0461::{set_reply_payload, ReplyReference, NS_REPLY};
    use waddle_xmpp::xep::{NotificationLevel, NS_DATA_FORMS};
    use waddle_xmpp_core::xep0359::StanzaId;
    use xmpp_parsers::message::{Lang, Message};

    let db = fresh_db("reply-push-preview").await;
    let store = NotificationOutboxStore::try_new(db.clone())
        .await
        .expect("outbox");
    let pubsub = DatabasePubSubStorage::open(Some("sqlite::memory:"))
        .await
        .expect("settings schema");
    let projection = NotificationSettingsProjectionStore::new(pubsub.database());
    let push_service = DatabasePushServiceStore::new_with_secret_key(db.clone(), ROOT_KEY)
        .await
        .expect("push service");
    DatabasePushRegistrationStore::try_new(db.clone())
        .await
        .expect("registrations");
    let recipient: BareJid = "juliet@example.com".parse().expect("recipient");
    let conversation: BareJid = "romeo@example.com".parse().expect("conversation");
    let service: BareJid = "push.example.com".parse().expect("push service JID");
    let node = push_service
        .ensure_node(&recipient, "web")
        .await
        .expect("node");
    push_service
        .upsert_device(
            &recipient,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test"),
        )
        .await
        .expect("device");
    push_service
        .register_first_party_node_for_owner(&recipient, &service.to_string(), node.node(), None)
        .await
        .expect("first-party registration");
    let registrations = InMemoryPushStore::new();
    registrations
        .register(PushSubscription {
            user_jid: recipient.to_string(),
            service_jid: service.to_string(),
            node: Some(node.node().to_owned()),
            publish_options: None,
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("XEP-0357 registration");
    projection
        .upsert(&NotificationSettingsProjection {
            owner_bare_jid: recipient.clone(),
            conversation_jid: conversation.clone(),
            conversation_kind: ConversationKind::Direct,
            mode: NotificationLevel::Always,
            rich_payload_opt_in: true,
            source_version: 1,
            updated_at_ms: 1,
            source: NotificationSettingsSource::Xep0402Bookmarks,
            source_item_jid: conversation.clone(),
        })
        .await
        .expect("rich push opt-in");

    let quote = "> Wherefore art thou, Romeo?\n";
    let mut reply = Message::new(None);
    reply.bodies.insert(Lang::new(), format!("{quote}Here."));
    set_reply_payload(&mut reply, &ReplyReference::new("original"));
    set_fallback_payloads(
        &mut reply,
        &[FallbackIndication::for_range(
            NS_REPLY,
            0,
            quote.chars().count(),
        )],
    );
    let sender = conversation
        .with_resource_str("phone")
        .expect("sender")
        .into();
    let candidate = direct_notification_candidate_from_envelope_for_test(
        &reply,
        &recipient,
        &sender,
        &StanzaId::new("archived-reply", recipient.clone().into()),
    )
    .expect("candidate");
    store
        .insert_candidate(&candidate)
        .await
        .expect("insert candidate");
    let blocking = InMemoryBlockingStorage::new();
    store
        .drain_pending_candidates_into_outbox(
            &registrations,
            &blocking,
            &projection,
            NotificationDrainDeps::new(&NoopRoomPolicy, &NoopDndReader, &NoopActivityReader),
            &service,
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 16,
            },
        )
        .await
        .expect("drain candidates");
    let jobs = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");
    assert_eq!(jobs.len(), 1);
    let outcome = store
        .publish_claimed_job(
            &jobs[0],
            &push_service,
            &registrations,
            &InMemoryInboxStorage::new(),
            &blocking,
            &service,
        )
        .await
        .expect("publish");
    assert!(matches!(
        outcome,
        NotificationOutboxPublishOutcome::Published { .. }
    ));
    let conn = db.guard().await.expect("database");
    let mut rows = conn
        .query("SELECT payload_xml FROM push_publish_jobs", ())
        .await
        .expect("published notification");
    let payload: Element = rows
        .next()
        .await
        .expect("read job")
        .expect("queued job")
        .get::<String>(0)
        .expect("payload XML")
        .parse()
        .expect("notification");
    let summary = payload.get_child("x", NS_DATA_FORMS).expect("summary form");
    let body = summary
        .children()
        .find(|field| field.attr("var") == Some("last-message-body"))
        .expect("rich body field")
        .get_child("value", NS_DATA_FORMS)
        .expect("body value")
        .text();
    assert_eq!(body, "Here.");
}

fn b64u(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Configure a fresh process before runtime/database threads exist. A lock in
/// this process cannot protect libc/third-party environment readers.
fn run_in_subprocess(test_name: &str, key: Option<&str>) -> bool {
    const CHILD_MARKER: &str = "WADDLE_VAPID_TEST_CHILD";
    if env::var(CHILD_MARKER).as_deref() == Ok(test_name) {
        return true;
    }
    let mut command = Command::new(env::current_exe().expect("test executable"));
    let qualified_name = format!("xep0357_push_notifications::{test_name}");
    command
        .args(["--exact", &qualified_name, "--nocapture"])
        .env(CHILD_MARKER, test_name)
        .env_remove(VAPID_ENV_VAR);
    if let Some(key) = key {
        command.env(VAPID_ENV_VAR, key);
    }
    let output = command.output().expect("run VAPID lifecycle subprocess");
    assert!(
        output.status.success(),
        "VAPID lifecycle subprocess failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    false
}

#[tokio::test]
async fn fresh_boot_generates_and_persists_keypair() {
    if !run_in_subprocess("fresh_boot_generates_and_persists_keypair", None) {
        return;
    }
    let db = fresh_db("vapid-fresh-generate").await;

    let signer = VapidStorage::load_or_provision(db.clone(), ROOT_KEY)
        .await
        .expect("provisions on fresh DB");

    // A kid was generated.
    let kid = signer.current_kid();
    let pk_bytes = signer
        .current_public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    assert_eq!(pk_bytes.len(), 65);
    assert_eq!(pk_bytes[0], 0x04);

    // Second boot reuses the same kid (loaded from DB, not regenerated).
    let signer2 = VapidStorage::load_or_provision(db, ROOT_KEY)
        .await
        .expect("reloads from DB");
    assert_eq!(signer2.current_kid(), kid);
    let pk_bytes2 = signer2
        .current_public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    assert_eq!(pk_bytes2, pk_bytes);
}

#[tokio::test]
async fn env_var_bootstrap_persists_without_mutating_environment() {
    let scalar = [0xAEu8; 32];
    let encoded = b64u(&scalar);
    if !run_in_subprocess(
        "env_var_bootstrap_persists_without_mutating_environment",
        Some(&encoded),
    ) {
        return;
    }

    let db = fresh_db("vapid-env-bootstrap").await;

    let signer = VapidStorage::load_or_provision(db.clone(), ROOT_KEY)
        .await
        .expect("env-bootstrap path provisions");
    let kid = signer.current_kid();

    assert_eq!(
        env::var(VAPID_ENV_VAR).expect("bootstrap environment retained"),
        encoded,
    );

    let connection = db.guard().await.expect("inspect stored bootstrap key");
    let mut rows = connection
        .query("SELECT kid, public_key FROM push_service_vapid_keys", ())
        .await
        .expect("read stored bootstrap key");
    let row = rows.next().await.expect("read row").expect("stored row");
    assert_eq!(row.get::<String>(0).expect("stored kid"), kid.to_string());

    // Verify the persisted public key matches what the env-supplied scalar
    // produces.
    let expected_pk = p256::SecretKey::from_slice(&scalar)
        .expect("env scalar")
        .public_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    let got_pk: Vec<u8> = row.get(1).expect("stored public key");
    assert_eq!(got_pk, expected_pk);
}

#[tokio::test]
async fn failed_lineage_placeholder_does_not_touch_storage_or_bootstrap_environment() {
    if !run_in_subprocess(
        "failed_lineage_placeholder_does_not_touch_storage_or_bootstrap_environment",
        Some("not-a-valid-vapid-key"),
    ) {
        return;
    }
    let db = fresh_db("vapid-placeholder").await;
    let _signer = VapidStorage::generate_ephemeral_signer().expect("stateless placeholder");
    let connection = db.guard().await.expect("inspect SQLite schema");
    let mut rows = connection
        .query(
            "SELECT count(*) FROM sqlite_master WHERE name = 'push_service_vapid_keys'",
            (),
        )
        .await
        .expect("inspect VAPID table");
    let row = rows.next().await.expect("read count").expect("count row");
    assert_eq!(row.get::<i64>(0).expect("table count"), 0);
    assert_eq!(
        env::var(VAPID_ENV_VAR).as_deref(),
        Ok("not-a-valid-vapid-key")
    );
}

#[tokio::test]
async fn env_var_persist_failure_retains_bootstrap_without_storing_key() {
    let encoded = b64u(&[0xAE; 32]);
    if !run_in_subprocess(
        "env_var_persist_failure_retains_bootstrap_without_storing_key",
        Some(&encoded),
    ) {
        return;
    }

    let db = fresh_db("vapid-env-persist-failure").await;
    {
        let connection = db.guard().await.expect("SQLite fixture connection");
        connection
            .execute(
                "CREATE TABLE push_service_vapid_keys (\
                   kid TEXT NOT NULL PRIMARY KEY, sealed_private_key TEXT NOT NULL, \
                   public_key BLOB NOT NULL, root_key_version INTEGER NOT NULL, \
                   created_at_ms INTEGER NOT NULL, retired_at_ms INTEGER)",
                (),
            )
            .await
            .expect("create VAPID fixture schema");
        connection
            .execute(
                "CREATE TRIGGER reject_vapid_insert BEFORE INSERT ON push_service_vapid_keys \
                 BEGIN SELECT RAISE(ABORT, 'fixture rejected VAPID persistence'); END",
                (),
            )
            .await
            .expect("install SQLite persistence failure");
    }

    let Err(error) = VapidStorage::load_or_provision(db.clone(), ROOT_KEY).await else {
        panic!("failed persistence must fail bootstrap");
    };
    assert!(matches!(
        error,
        VapidLoadError::DbWrite {
            stage: VapidDbWriteStage::InsertRow,
            ..
        }
    ));
    assert_eq!(
        env::var(VAPID_ENV_VAR).expect("bootstrap secret retained after failed persist"),
        encoded,
    );
    let connection = db.guard().await.expect("inspect durable fixture state");
    let mut rows = connection
        .query("SELECT COUNT(*) FROM push_service_vapid_keys", ())
        .await
        .expect("count stored VAPID keys");
    let row = rows
        .next()
        .await
        .expect("read count row")
        .expect("count row");
    let stored_keys: i64 = row.get(0).expect("stored key count");
    assert_eq!(stored_keys, 0, "failed bootstrap must not store a key");
}

#[tokio::test]
async fn env_var_malformed_does_not_brick_boot_silently() {
    if !run_in_subprocess(
        "env_var_malformed_does_not_brick_boot_silently",
        Some("not-base64url-and-also-wrong-length"),
    ) {
        return;
    }

    let db = fresh_db("vapid-env-malformed").await;
    let result = VapidStorage::load_or_provision(db, ROOT_KEY).await;
    assert!(result.is_err(), "malformed env scalar must surface as Err");
    // The bootstrap secret remains available on failure for diagnosis/retry.
    assert!(
        env::var(VAPID_ENV_VAR).is_ok(),
        "env var must NOT be removed on parse error"
    );
}

#[tokio::test]
async fn sign_and_verify_round_trip_under_loaded_key() {
    if !run_in_subprocess("sign_and_verify_round_trip_under_loaded_key", None) {
        return;
    }
    let db = fresh_db("vapid-sign-verify").await;

    let signer = VapidStorage::load_or_provision(db, ROOT_KEY)
        .await
        .expect("provisions");

    use url::Url;
    use waddle_xmpp::push::types::VapidSub;
    use waddle_xmpp::push::vapid::aud_for;
    let endpoint = Url::parse("https://fcm.googleapis.com/fcm/send/abc").unwrap();
    let aud = aud_for(&endpoint).expect("valid endpoint");
    let sub = VapidSub::default_for_domain("example.com").unwrap();
    let jwt = signer.sign(&aud, &sub).expect("sign");

    // Verify the JWT validates under the signer's own public key — proves
    // the persisted-and-loaded private key actually signs correctly.
    use p256::pkcs8::EncodePublicKey;
    let pk_pem = signer
        .current_public_key()
        .to_public_key_pem(Default::default())
        .expect("public-key PEM");
    let decoding_key =
        jsonwebtoken::DecodingKey::from_ec_pem(pk_pem.as_bytes()).expect("decoding key");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::ES256);
    validation.set_audience(&["https://fcm.googleapis.com"]);
    let _ = jsonwebtoken::decode::<serde_json::Value>(jwt.as_str(), &decoding_key, &validation)
        .expect("JWT verifies under loaded public key");
}

/// A lost Phase C rebuild keeps canonical push preview and processing hints.
#[test]
fn recovery_envelope_preserves_push_body_and_hints() {
    use waddle_server::notification_outbox::{
        candidate_from_envelope, GroupchatCandidateIdentity, NotificationThreadId,
    };
    use waddle_xmpp::xep::xep0334;
    use waddle_xmpp::xep::xep0421::OccupantIdSecret;

    let owner = "juliet@example.com".parse().expect("owner");
    let room: jid::BareJid = "room@conference.example.com".parse().expect("room");
    let sender = room.with_resource_str("romeo").expect("occupant").into();
    let archive = waddle_xmpp_core::xep0359::StanzaId::new("frozen", room.clone().into());
    let secret = OccupantIdSecret::try_new(vec![7; 32]).expect("secret");
    let mut envelope = xmpp_parsers::message::Message::new(None);
    envelope.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "canonical preview".to_owned(),
    );
    envelope.bodies.insert(
        xmpp_parsers::message::Lang::from("fr"),
        "autre aperçu".to_owned(),
    );
    let rebuild = |message: &xmpp_parsers::message::Message| {
        candidate_from_envelope(
            message,
            GroupchatCandidateIdentity {
                owner: &owner,
                room: &room,
                sender: &sender,
                thread_id: NotificationThreadId::root(),
                archive_stanza_id: &archive,
                is_live_occupant: false,
                sender_can_broadcast_channel_mention: false,
            },
            &secret,
        )
        .expect("rebuild candidate")
    };
    assert_eq!(
        rebuild(&envelope).last_message_body(),
        Some("canonical preview")
    );
    for hint in [xep0334::Hint::NoStore, xep0334::Hint::NoPermanentStore] {
        envelope.payloads.push(
            xmpp_parsers::minidom::Element::builder(hint.element_name(), xep0334::NS_HINTS).build(),
        );
    }
    let candidate = rebuild(&envelope);
    assert_eq!(candidate.last_message_body(), None);
    assert!(candidate.no_store());
    assert!(candidate.no_permanent_store());
    assert!(!candidate.reaction());
    assert_eq!(candidate.archive_stanza_id(), &archive);
}
