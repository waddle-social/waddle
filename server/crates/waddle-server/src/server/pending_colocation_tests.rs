//! Boot rejects split pending stores before schema initialization.
use super::{create_ingress_pending_storage, IngressColocationError};

#[tokio::test]
async fn sqlite_pending_requires_the_same_file_without_clustering() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let global =
        crate::db::Database::open_local("pending-colocation", directory.path().join("global.db"))
            .await
            .expect("global");
    create_ingress_pending_storage(Some(global.database_url()), &global)
        .await
        .expect("colocated pending");
    create_ingress_pending_storage(None, &global)
        .await
        .expect("unset override shares durable global storage");
    let memory_error = create_ingress_pending_storage(Some("sqlite::memory:"), &global)
        .await
        .err()
        .expect("durable global database rejects private memory pending storage");
    assert!(matches!(
        memory_error.downcast_ref::<IngressColocationError>(),
        Some(IngressColocationError::SqliteDatabase)
    ));
    let separate =
        crate::db::Database::open_local("separate-pending", directory.path().join("pending.db"))
            .await
            .expect("separate");
    let error = create_ingress_pending_storage(Some(separate.database_url()), &global)
        .await
        .err()
        .expect("startup rejects split pending database");
    assert!(matches!(
        error.downcast_ref::<IngressColocationError>(),
        Some(IngressColocationError::SqliteDatabase)
    ));
    let objects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(separate.sqlite_pool().expect("split SQLite pool"))
        .await
        .expect("split pending database remains empty");
    assert_eq!(
        objects, 0,
        "rejected pending URL must not create schema objects"
    );
}

#[tokio::test]
async fn sqlite_pending_private_memory_shares_the_ingress_pool() {
    let global = crate::db::Database::in_memory("pending-colocation")
        .await
        .expect("global");
    global
        .execute("CREATE TABLE shared_pool_marker (id INTEGER)")
        .await
        .expect("marker");
    let pending = create_ingress_pending_storage(None, &global)
        .await
        .expect("shared pending");
    pending
        .database()
        .execute("INSERT INTO shared_pool_marker VALUES (1)")
        .await
        .expect("pending uses the same private database");
}
