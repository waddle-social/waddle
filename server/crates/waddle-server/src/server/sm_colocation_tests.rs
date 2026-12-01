//! Boot rejects split SM stores before schema initialization or session hydration.
use super::{create_ingress_sm_storage, IngressColocationError};

#[tokio::test]
async fn sqlite_sm_requires_the_same_file_without_clustering() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let global =
        crate::db::Database::open_local("sm-colocation", directory.path().join("global.db"))
            .await
            .expect("global");
    create_ingress_sm_storage(Some(global.database_url()), &global)
        .await
        .expect("colocated sm");
    create_ingress_sm_storage(None, &global)
        .await
        .expect("unset override shares durable global storage");
    let memory_error = create_ingress_sm_storage(Some("sqlite::memory:"), &global)
        .await
        .err()
        .expect("durable global database rejects private memory sm storage");
    assert!(matches!(
        memory_error.downcast_ref::<IngressColocationError>(),
        Some(IngressColocationError::SqliteDatabase)
    ));
    let separate = crate::db::Database::open_local("separate-sm", directory.path().join("sm.db"))
        .await
        .expect("separate");
    let error = create_ingress_sm_storage(Some(separate.database_url()), &global)
        .await
        .err()
        .expect("startup rejects split sm database");
    assert!(matches!(
        error.downcast_ref::<IngressColocationError>(),
        Some(IngressColocationError::SqliteDatabase)
    ));
    let objects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(separate.sqlite_pool().expect("split SQLite pool"))
        .await
        .expect("split sm database remains empty");
    assert_eq!(objects, 0, "rejected sm URL must not create schema objects");
}

#[tokio::test]
async fn sqlite_sm_private_memory_shares_the_ingress_pool() {
    let global = crate::db::Database::in_memory("sm-colocation")
        .await
        .expect("global");
    let sm = create_ingress_sm_storage(None, &global)
        .await
        .expect("shared SM");
    global
        .execute("INSERT INTO sm_sessions SELECT * FROM sm_sessions WHERE 1 = 0")
        .await
        .expect("SM schema initialized on the same private ingress database");
    assert!(sm.list_all_sessions().await.expect("sessions").is_empty());
}
