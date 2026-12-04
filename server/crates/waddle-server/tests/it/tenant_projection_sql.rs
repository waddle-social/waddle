//! The local projection writes of ingress settlement run on a per-tenant
//! Turso database (ADR-0022). The turso engine rejects a subquery in an
//! upsert's `DO UPDATE ... WHERE`, which the link-preview reference write once
//! used, so every such effect failed at settlement and was retried by each
//! recovery sweep forever.
#![cfg(feature = "test-support")]

use chrono::{DateTime, TimeZone, Utc};
use uuid::Uuid;
use waddle_server::db::Database;
use waddle_server::test_support::apply_link_preview_media_ref;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};
use waddle_xmpp::ingress::{LinkPreviewMediaRefMutation, LinkPreviewMediaRefState};
use waddle_xmpp_core::mam::RichMessageId;
use waddle_xmpp_core::xep0359::StanzaId;

async fn tenant_database(dir: &std::path::Path) -> Database {
    let template = dir.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("build template");
    let path = dir.join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision tenant");
    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open tenant");
    Database::from_tenant_db("tenant-projection", db)
}

fn at(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, second)
        .single()
        .expect("valid time")
}

fn mutation(
    slot: Uuid,
    archive_id: &str,
    state: LinkPreviewMediaRefState,
) -> LinkPreviewMediaRefMutation {
    let archive: jid::BareJid = "room@muc.example.test".parse().expect("archive jid");
    LinkPreviewMediaRefMutation {
        upload_slot_id: slot,
        archive: archive.clone(),
        message_id: RichMessageId::try_new("message-1").expect("message id"),
        current_archive_stanza_id: StanzaId::new(archive_id, jid::Jid::from(archive)),
        state,
    }
}

/// The reference rows as `(current_archive_id, state)`.
async fn references(db: &Database) -> Vec<(String, String)> {
    let connection = db.guard().await.expect("guard");
    let mut rows = connection
        .query(
            "SELECT current_archive_id, state FROM link_preview_media_refs ORDER BY current_archive_id",
            (),
        )
        .await
        .expect("query references");
    let mut found = Vec::new();
    while let Some(row) = rows.next().await.expect("next row") {
        found.push((row.get(0).expect("archive id"), row.get(1).expect("state")));
    }
    found
}

#[tokio::test]
async fn link_preview_reference_writes_settle_on_tenant_turso() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    let slot = Uuid::new_v4();
    db.guard()
        .await
        .expect("guard")
        .execute(
            "INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, expires_at) \
             VALUES (?, 'a@example.test', 'f.png', 1, 'image/png', '2099-01-01T00:00:00Z')",
            waddle_server::db_params![slot.to_string()],
        )
        .await
        .expect("insert slot");

    // A reference to a slot this deployment does not hold writes nothing.
    apply_link_preview_media_ref(
        &db,
        &mutation(
            Uuid::new_v4(),
            "archive-1",
            LinkPreviewMediaRefState::Current,
        ),
        at(1),
    )
    .await
    .expect("a reference to an unknown slot settles");
    assert!(references(&db).await.is_empty());

    // First write inserts, and replaying it is a no-op.
    for _ in 0..2 {
        apply_link_preview_media_ref(
            &db,
            &mutation(slot, "archive-1", LinkPreviewMediaRefState::Current),
            at(1),
        )
        .await
        .expect("current reference settles");
    }
    assert_eq!(
        references(&db).await,
        vec![("archive-1".to_owned(), "current".to_owned())]
    );

    // A correction moves the reference to the newer revision.
    apply_link_preview_media_ref(
        &db,
        &mutation(slot, "archive-2", LinkPreviewMediaRefState::Current),
        at(2),
    )
    .await
    .expect("corrected reference settles");
    assert_eq!(
        references(&db).await,
        vec![("archive-2".to_owned(), "current".to_owned())]
    );

    // A stale write older than the stored reference changes nothing.
    apply_link_preview_media_ref(
        &db,
        &mutation(slot, "archive-1", LinkPreviewMediaRefState::Current),
        at(1),
    )
    .await
    .expect("stale reference settles");
    assert_eq!(
        references(&db).await,
        vec![("archive-2".to_owned(), "current".to_owned())]
    );

    // Unreferencing the current revision marks it.
    apply_link_preview_media_ref(
        &db,
        &mutation(slot, "archive-2", LinkPreviewMediaRefState::Unreferenced),
        at(3),
    )
    .await
    .expect("unreference settles");
    assert_eq!(
        references(&db).await,
        vec![("archive-2".to_owned(), "unreferenced".to_owned())]
    );
}
