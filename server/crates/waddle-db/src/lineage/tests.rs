use std::str::FromStr;

use super::{
    adopt_if_matched, enroll, ensure_table, verify, verify_in_write_transaction, AdoptOutcome,
    DeploymentUuid, LineageError, LineageUuid,
};
use crate::lineage::LineageConfig;
use crate::{Database, DatabaseError};

fn configured() -> LineageConfig {
    LineageConfig {
        deployment_uuid: Some(
            DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90001")
                .expect("valid deployment UUID"),
        ),
        action: None,
    }
}

fn unconfigured() -> LineageConfig {
    LineageConfig::default()
}

fn lineage_error(error: DatabaseError) -> LineageError {
    match error {
        DatabaseError::Lineage(error) => error,
        other => panic!("expected lineage error, got {other}"),
    }
}

#[tokio::test]
async fn sqlite_enroll_is_idempotent() {
    let db = Database::in_memory("lineage-enroll-idempotent")
        .await
        .expect("open sqlite database");
    let first = enroll(&db, &configured()).await.expect("first enrollment");
    let second = enroll(&db, &configured()).await.expect("second enrollment");

    assert_eq!(second, first);
}

#[tokio::test]
async fn sqlite_verify_missing_row_fails_closed() {
    let db = Database::in_memory("lineage-missing")
        .await
        .expect("open sqlite database");
    ensure_table(&db).await.expect("bootstrap lineage table");

    assert_eq!(
        lineage_error(
            verify(&db, &configured())
                .await
                .expect_err("missing row fails")
        ),
        LineageError::MissingRow
    );
}

#[tokio::test]
async fn sqlite_verify_rejects_deployment_mismatch() {
    let db = Database::in_memory("lineage-deployment-mismatch")
        .await
        .expect("open sqlite database");
    enroll(&db, &configured()).await.expect("enroll lineage");
    let mismatch = LineageConfig {
        deployment_uuid: Some(
            DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90002")
                .expect("valid mismatch UUID"),
        ),
        action: None,
    };

    assert!(matches!(
        lineage_error(verify(&db, &mismatch).await.expect_err("mismatch fails")),
        LineageError::DeploymentUuidMismatch { .. }
    ));
}

#[tokio::test]
async fn sqlite_verify_rejects_unconfigured_deployment() {
    let db = Database::in_memory("lineage-deployment-unconfigured")
        .await
        .expect("open sqlite database");
    enroll(&db, &configured()).await.expect("enroll lineage");

    assert!(matches!(
        lineage_error(
            verify(&db, &unconfigured())
                .await
                .expect_err("unconfigured deployment fails")
        ),
        LineageError::DeploymentUuidUnconfigured { .. }
    ));
}

#[tokio::test]
async fn sqlite_adopt_rotates_lineage() {
    let db = Database::in_memory("lineage-adopt")
        .await
        .expect("open sqlite database");
    let original = enroll(&db, &configured()).await.expect("enroll lineage");
    let AdoptOutcome::Adopted { attested, .. } =
        adopt_if_matched(&db, &configured(), &[original.lineage_uuid])
            .await
            .expect("adopt lineage")
    else {
        panic!("expected adoption");
    };

    assert_ne!(attested.lineage_uuid, original.lineage_uuid);
    assert_eq!(
        verify(&db, &configured()).await.expect("verify adopted"),
        attested
    );
}

#[tokio::test]
async fn sqlite_adopt_requires_expected_lineage() {
    let db = Database::in_memory("lineage-adopt-wrong-expected")
        .await
        .expect("open sqlite database");
    let enrolled = enroll(&db, &configured()).await.expect("enroll lineage");
    let wrong =
        LineageUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90003").expect("valid expected UUID");

    // An expected UUID that matches nothing is a read-only no-op; the row
    // is untouched (the startup gate reports unmatched entries separately).
    assert_eq!(
        adopt_if_matched(&db, &configured(), &[wrong])
            .await
            .expect("unmatched adopt is read-only"),
        AdoptOutcome::NotMatched
    );
    assert_eq!(
        verify(&db, &configured())
            .await
            .expect("verify")
            .lineage_uuid,
        enrolled.lineage_uuid
    );
}

#[tokio::test]
async fn sqlite_enroll_requires_deployment_uuid() {
    let db = Database::in_memory("lineage-enroll-no-deployment")
        .await
        .expect("open sqlite database");

    assert!(matches!(
        lineage_error(
            enroll(&db, &unconfigured())
                .await
                .expect_err("enrollment without deployment UUID fails")
        ),
        LineageError::DeploymentUuidRequired
    ));
}

#[tokio::test]
async fn sqlite_rejects_malformed_table() {
    let db = Database::in_memory("lineage-malformed-table")
        .await
        .expect("open sqlite database");
    db.execute("CREATE TABLE _lineage (id INTEGER PRIMARY KEY)")
        .await
        .expect("create malformed table");

    assert!(matches!(
        lineage_error(ensure_table(&db).await.expect_err("malformed table fails")),
        LineageError::MalformedTable { .. }
    ));
}

#[tokio::test]
async fn sqlite_rejects_unknown_format_and_invalid_uuid() {
    let db = Database::in_memory("lineage-invalid-record")
        .await
        .expect("open sqlite database");
    enroll(&db, &configured()).await.expect("enroll lineage");
    db.execute("UPDATE _lineage SET format = 2")
        .await
        .expect("tamper format");
    assert_eq!(
        lineage_error(verify(&db, &configured()).await.expect_err("format fails")),
        LineageError::UnknownFormat { found: 2 }
    );

    db.execute("UPDATE _lineage SET format = 1, lineage_uuid = 'not-a-uuid'")
        .await
        .expect("tamper UUID");
    assert!(matches!(
        lineage_error(verify(&db, &configured()).await.expect_err("UUID fails")),
        LineageError::InvalidUuid {
            field: "lineage_uuid",
            ..
        }
    ));
}

#[tokio::test]
async fn sqlite_adopt_if_matched_rotates_only_the_named_boundary() {
    let db = Database::in_memory("lineage-adopt-if-matched")
        .await
        .expect("open sqlite database");
    let original = enroll(&db, &configured()).await.expect("enroll lineage");

    // Matched: rotates.
    let outcome = adopt_if_matched(&db, &configured(), &[original.lineage_uuid])
        .await
        .expect("adopt matched boundary");
    let AdoptOutcome::Adopted { matched, attested } = outcome else {
        panic!("expected adoption, got {outcome:?}");
    };
    assert_eq!(matched, original.lineage_uuid);
    assert_ne!(attested.lineage_uuid, original.lineage_uuid);

    // Re-applying the SAME expected list against the now-rotated row is the
    // shared-database second-store case: a read-only no-op, not an error.
    let outcome = adopt_if_matched(&db, &configured(), &[original.lineage_uuid])
        .await
        .expect("second application is read-only");
    assert_eq!(outcome, AdoptOutcome::NotMatched);
    assert_eq!(
        verify(&db, &configured())
            .await
            .expect("verify")
            .lineage_uuid,
        attested.lineage_uuid,
    );
}

#[tokio::test]
async fn sqlite_rejects_multiple_lineage_rows() {
    let db = Database::in_memory("lineage-multi-row")
        .await
        .expect("open sqlite database");
    // A pre-existing table without the singleton PK/CHECK can hold several
    // rows; build that shape by hand.
    db.execute(
        "CREATE TABLE _lineage (id INTEGER, format INTEGER NOT NULL, lineage_uuid TEXT NOT NULL,          deployment_uuid TEXT NOT NULL, pg_system_identifier TEXT, pg_database_oid TEXT,          pg_database_name TEXT, pg_schema_oid TEXT, pg_schema_name TEXT,          stamped_at TEXT NOT NULL DEFAULT (datetime('now')))",
    )
    .await
    .expect("create constraint-free lineage table");
    for _ in 0..2 {
        db.execute(
            "INSERT INTO _lineage (id, format, lineage_uuid, deployment_uuid)              VALUES (1, 1, '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001',              '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001')",
        )
        .await
        .expect("insert duplicate lineage row");
    }

    assert!(matches!(
        lineage_error(
            verify(&db, &configured())
                .await
                .expect_err("multiple rows fail closed")
        ),
        LineageError::MalformedTable { .. }
    ));
}

#[tokio::test]
async fn sqlite_tolerates_additive_future_columns() {
    let db = Database::in_memory("lineage-extra-column")
        .await
        .expect("open sqlite database");
    enroll(&db, &configured()).await.expect("enroll lineage");
    db.execute("ALTER TABLE _lineage ADD COLUMN future_field TEXT")
        .await
        .expect("add future column");

    // Format-1 columns are a subset: bootstrap validation and verify still
    // work, preserving the format-based evolution story.
    ensure_table(&db).await.expect("extra column tolerated");
    verify(&db, &configured())
        .await
        .expect("verify tolerates additive columns");
}

mod sticky_success {
    use std::sync::{Arc, Mutex};

    use super::super::{
        AttestedLineage, DurableStore, LineageAttestor, LineageRegistryBuilder, LineageStatus,
    };
    use crate::lineage::LineageConfig;
    use crate::DatabaseError;
    use std::collections::VecDeque;

    struct ScriptedAttestor {
        script: Mutex<VecDeque<Result<AttestedLineage, DatabaseError>>>,
    }

    impl ScriptedAttestor {
        fn new(script: Vec<Result<AttestedLineage, DatabaseError>>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
            })
        }
    }

    #[async_trait::async_trait]
    impl LineageAttestor for ScriptedAttestor {
        async fn attest(&self, _config: &LineageConfig) -> Result<AttestedLineage, DatabaseError> {
            self.script
                .lock()
                .expect("script lock")
                .pop_front()
                .expect("scripted attestation available")
        }
    }

    fn transport_error() -> DatabaseError {
        DatabaseError::Tenant(waddle_tenancy::TenantDbError::Closed)
    }

    fn registry_with(
        script: Vec<Result<AttestedLineage, DatabaseError>>,
    ) -> super::super::LineageRegistry {
        let mut builder = LineageRegistryBuilder::default();
        builder.register_probe(DurableStore::Global, ScriptedAttestor::new(script));
        builder.seal()
    }

    #[tokio::test]
    async fn transport_error_without_prior_proof_is_transient_only() {
        let registry = registry_with(vec![Err(transport_error())]);
        let config = LineageConfig::default();
        let report = registry
            .attest(&config, std::time::Duration::from_secs(5))
            .await;
        assert_eq!(
            report.failures(),
            &[(DurableStore::Global, LineageStatus::ProbeError)]
        );
        assert!(report.is_transient_only());
    }
}

#[tokio::test]
async fn adopt_list_rotates_each_matching_boundary() {
    // Two distinct durable boundaries, one comma-list action naming both
    // old lineage UUIDs: each boundary rotates on its own match.
    let db_a = Database::in_memory("lineage-adopt-list-a")
        .await
        .expect("open boundary a");
    let db_b = Database::in_memory("lineage-adopt-list-b")
        .await
        .expect("open boundary b");
    let enrolled_a = enroll(&db_a, &configured()).await.expect("enroll a");
    let enrolled_b = enroll(&db_b, &configured()).await.expect("enroll b");
    let expected = [enrolled_a.lineage_uuid, enrolled_b.lineage_uuid];

    let AdoptOutcome::Adopted { matched, .. } = adopt_if_matched(&db_a, &configured(), &expected)
        .await
        .expect("adopt boundary a")
    else {
        panic!("boundary a should match");
    };
    assert_eq!(matched, enrolled_a.lineage_uuid);
    let AdoptOutcome::Adopted { matched, .. } = adopt_if_matched(&db_b, &configured(), &expected)
        .await
        .expect("adopt boundary b")
    else {
        panic!("boundary b should match");
    };
    assert_eq!(matched, enrolled_b.lineage_uuid);

    let rotated_a = verify(&db_a, &configured()).await.expect("verify a");
    let rotated_b = verify(&db_b, &configured()).await.expect("verify b");
    assert_ne!(rotated_a.lineage_uuid, enrolled_a.lineage_uuid);
    assert_ne!(rotated_b.lineage_uuid, enrolled_b.lineage_uuid);
    assert_ne!(rotated_a.lineage_uuid, rotated_b.lineage_uuid);
}

#[tokio::test]
async fn sqlite_rejects_single_row_with_wrong_id() {
    let db = Database::in_memory("lineage-wrong-id-row")
        .await
        .expect("open sqlite database");
    db.execute(
        "CREATE TABLE _lineage (id INTEGER, format INTEGER NOT NULL, lineage_uuid TEXT NOT NULL, \
         deployment_uuid TEXT NOT NULL, pg_system_identifier TEXT, pg_database_oid TEXT, \
         pg_database_name TEXT, pg_schema_oid TEXT, pg_schema_name TEXT, \
         stamped_at TEXT NOT NULL DEFAULT (datetime('now')))",
    )
    .await
    .expect("create constraint-free lineage table");
    db.execute(
        "INSERT INTO _lineage (id, format, lineage_uuid, deployment_uuid) \
         VALUES (7, 1, '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001', \
         '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001')",
    )
    .await
    .expect("insert row with wrong id");

    // Both verify AND enroll must refuse: an enroll that missed this row via
    // `WHERE id = 1` would write a second row into a "singleton" table.
    assert!(matches!(
        lineage_error(
            verify(&db, &configured())
                .await
                .expect_err("verify refuses")
        ),
        LineageError::MalformedTable { .. }
    ));
    assert!(matches!(
        lineage_error(
            enroll(&db, &configured())
                .await
                .expect_err("enroll refuses")
        ),
        LineageError::MalformedTable { .. }
    ));
}

/// The synchronous attestation inside a write closure refuses exactly what the
/// asynchronous one refuses, with the same typed errors, and attests the same
/// record.
#[tokio::test]
async fn write_closure_attestation_matches_the_async_attestation() {
    let mismatch = LineageConfig {
        deployment_uuid: Some(
            DeploymentUuid::from_str("018f47b2-4b2e-7a3a-9a4c-52a5a6a90002")
                .expect("valid mismatch UUID"),
        ),
        action: None,
    };
    let db = Database::in_memory("lineage-write-parity")
        .await
        .expect("open sqlite database");

    // No row yet.
    ensure_table(&db).await.expect("bootstrap lineage table");
    let in_write =
        |config: LineageConfig| db.write(move |tx| verify_in_write_transaction(tx, &config));
    assert_eq!(
        lineage_error(in_write(configured()).await.expect_err("missing row")),
        LineageError::MissingRow
    );

    let enrolled = enroll(&db, &configured()).await.expect("enroll lineage");
    assert_eq!(
        in_write(configured()).await.expect("attests"),
        enrolled,
        "the same record"
    );
    assert!(matches!(
        lineage_error(in_write(mismatch).await.expect_err("mismatch")),
        LineageError::DeploymentUuidMismatch { .. }
    ));
    assert!(matches!(
        lineage_error(in_write(unconfigured()).await.expect_err("unconfigured")),
        LineageError::DeploymentUuidUnconfigured { .. }
    ));

    // A second row is a malformed singleton, whichever path reads it.
    db.execute("DROP TABLE _lineage").await.expect("drop");
    db.execute(
        "CREATE TABLE _lineage (id INTEGER, format INTEGER NOT NULL, lineage_uuid TEXT NOT NULL, deployment_uuid TEXT NOT NULL, stamped_at TEXT NOT NULL DEFAULT (datetime('now')))",
    )
    .await
    .expect("create constraint-free lineage table");
    for _ in 0..2 {
        db.execute(
            "INSERT INTO _lineage (id, format, lineage_uuid, deployment_uuid) VALUES (1, 1, '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001', '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001')",
        )
        .await
        .expect("insert duplicate lineage row");
    }
    assert!(matches!(
        lineage_error(in_write(configured()).await.expect_err("two rows")),
        LineageError::MalformedTable { .. }
    ));
}
