use std::str::FromStr;
use std::time::Duration;

use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};

use super::{adopt_tenant_if_matched, bootstrap_tenant, tenant_lineage_registry, verify_tenant};
use crate::config::LineageConfig;
use crate::db::lineage::{
    AdoptOutcome, DeploymentUuid, DurableStore, LineageAction, LineageError, LineageStatus,
    LineageUuid,
};
use crate::db::{Database, DatabaseError};

const DEPLOYMENT: &str = "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001";

fn config(action: Option<LineageAction>) -> LineageConfig {
    LineageConfig {
        deployment_uuid: Some(DeploymentUuid::from_str(DEPLOYMENT).expect("uuid")),
        action,
    }
}

async fn tenant_database(dir: &std::path::Path) -> Database {
    let template = dir.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("template");
    let path = dir.join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision");
    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open");
    Database::from_tenant_db("tenant-lineage", db)
}

fn lineage_error(error: DatabaseError) -> LineageError {
    match error {
        DatabaseError::Lineage(error) => error,
        other => panic!("expected lineage error, got {other}"),
    }
}

async fn activate_epoch(db: &Database, lineage: &str) {
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "UPDATE ingress_protocol_epoch SET epoch = 1, activated_at = '2026-12-02T00:00:00Z', \
         lineage_uuid = ? WHERE id = 1",
        crate::db_params![lineage.to_string()],
    )
    .await
    .expect("activate epoch");
}

async fn epoch_lineage(db: &Database) -> Option<String> {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT lineage_uuid FROM ingress_protocol_epoch WHERE id = 1",
            (),
        )
        .await
        .expect("query");
    rows.next()
        .await
        .expect("next")
        .expect("row")
        .get::<Option<String>>(0)
        .expect("decode")
}

#[tokio::test]
async fn a_fresh_tenant_is_unenrolled_then_enrolled_and_verified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    // The baseline has no `_lineage` table, so the first verify must fail
    // closed rather than attest an unenrolled tenant.
    assert!(verify_tenant(&db, &config(None)).await.is_err());

    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("enroll");
    let attested = verify_tenant(&db, &config(None)).await.expect("verify");
    assert_eq!(attested.deployment_uuid.to_string(), DEPLOYMENT);
    // Idempotent: a second enrollment keeps the lineage.
    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("re-enroll");
    assert_eq!(
        verify_tenant(&db, &config(None))
            .await
            .expect("verify again"),
        attested
    );
}

#[tokio::test]
async fn verify_rejects_a_deployment_mismatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("enroll");
    let other = LineageConfig {
        deployment_uuid: Some(
            DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90002").expect("uuid"),
        ),
        action: None,
    };
    assert!(matches!(
        lineage_error(verify_tenant(&db, &other).await.expect_err("mismatch")),
        LineageError::DeploymentUuidMismatch { .. }
    ));
}

#[tokio::test]
async fn an_activated_epoch_must_be_bound_to_the_tenants_lineage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("enroll");
    let attested = verify_tenant(&db, &config(None)).await.expect("epoch 0");

    activate_epoch(&db, &attested.lineage_uuid.to_string()).await;
    verify_tenant(&db, &config(None))
        .await
        .expect("epoch bound to this lineage");

    activate_epoch(&db, "018f47b2-4b2e-7a3a-9a4c-52a5a6a90099").await;
    assert!(matches!(
        lineage_error(
            verify_tenant(&db, &config(None))
                .await
                .expect_err("foreign epoch binding")
        ),
        LineageError::EpochLineageMismatch { epoch: 1, .. }
    ));
}

#[tokio::test]
async fn adoption_rotates_the_lineage_and_rebinds_the_epoch_atomically() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("enroll");
    let old = verify_tenant(&db, &config(None)).await.expect("old");
    activate_epoch(&db, &old.lineage_uuid.to_string()).await;

    // A UUID that names no boundary here changes nothing.
    let unrelated = LineageUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90077").expect("uuid");
    assert_eq!(
        adopt_tenant_if_matched(&db, &config(None), &[unrelated])
            .await
            .expect("not matched"),
        AdoptOutcome::NotMatched
    );
    assert_eq!(
        verify_tenant(&db, &config(None)).await.expect("unchanged"),
        old
    );

    let matched = bootstrap_tenant(
        &db,
        &config(Some(LineageAction::Adopt(vec![old.lineage_uuid]))),
    )
    .await
    .expect("adopt");
    assert_eq!(matched, Some(old.lineage_uuid));
    let new = verify_tenant(&db, &config(None))
        .await
        .expect("verifies with the epoch rebound");
    assert_ne!(new.lineage_uuid, old.lineage_uuid);
    assert_eq!(epoch_lineage(&db).await, Some(new.lineage_uuid.to_string()));
}

#[tokio::test]
async fn the_tenant_registry_attests_one_boundary_for_every_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    let registry = tenant_lineage_registry(db.clone());

    let before = registry.attest(&config(None), Duration::from_secs(5)).await;
    assert_eq!(
        before.failures(),
        &[(DurableStore::Tenant, LineageStatus::MissingLineage)]
    );

    bootstrap_tenant(&db, &config(Some(LineageAction::Enroll)))
        .await
        .expect("enroll");
    let registry = tenant_lineage_registry(db.clone());
    assert!(registry
        .attest(&config(None), Duration::from_secs(5))
        .await
        .is_attested());

    activate_epoch(&db, "018f47b2-4b2e-7a3a-9a4c-52a5a6a90099").await;
    let report = registry.attest(&config(None), Duration::from_secs(5)).await;
    assert_eq!(
        report.failures(),
        &[(DurableStore::Tenant, LineageStatus::EpochLineageMismatch)]
    );
}

#[tokio::test]
async fn a_tenant_that_never_served_enrolls_itself_without_the_one_shot_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    assert!(verify_tenant(&db, &config(None)).await.is_err());

    assert!(super::enroll_if_never_activated(&db, &config(None))
        .await
        .expect("enroll"));
    verify_tenant(&db, &config(None)).await.expect("verified");
    // Already enrolled: the lineage is kept and nothing is replaced.
    let before = verify_tenant(&db, &config(None)).await.expect("verify");
    assert!(super::enroll_if_never_activated(&db, &config(None))
        .await
        .expect("again"));
    assert_eq!(
        verify_tenant(&db, &config(None)).await.expect("verify"),
        before
    );
}

#[tokio::test]
async fn a_tenant_with_an_activated_epoch_and_no_lineage_is_left_for_an_operator() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    {
        let conn = db.guard().await.expect("guard");
        conn.execute(
            "UPDATE ingress_protocol_epoch SET epoch = 1, lineage_uuid = '00000000-0000-4000-8000-000000000001' WHERE id = 1",
            (),
        )
        .await
        .expect("activate");
    }
    assert!(!super::enroll_if_never_activated(&db, &config(None))
        .await
        .expect("refused"));
    assert!(verify_tenant(&db, &config(None)).await.is_err());
}
