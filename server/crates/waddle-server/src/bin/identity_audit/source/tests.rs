use tempfile::TempDir;

use super::{read, Collector, Driver, StoredRow};
use crate::model::{AccountSource, AuditError};

/// Run `statements` against the SQLite file at `path`, creating it if absent.
async fn execute(path: &std::path::Path, statements: &[&str]) {
    let database = turso::Builder::new_local(path.to_str().expect("utf-8 path"))
        .build()
        .await
        .expect("fixture database");
    let connection = database.connect().expect("fixture connection");
    for statement in statements {
        connection
            .execute(statement, ())
            .await
            .expect("fixture statement");
    }
    connection
        .execute("PRAGMA wal_checkpoint(TRUNCATE)", ())
        .await
        .ok();
}

async fn fixture() -> (TempDir, String) {
    let directory = tempfile::tempdir().expect("fixture dir");
    let path = directory.path().join("accounts.sqlite");
    execute(
        &path,
        &[
            "CREATE TABLE users(jid TEXT PRIMARY KEY, xmpp_localpart TEXT, localpart_key TEXT)",
            "CREATE TABLE native_users(id INTEGER PRIMARY KEY, username TEXT, domain TEXT, jid_key TEXT)",
            "INSERT INTO users VALUES('alice@home.example.test','alice','alice')",
            "INSERT INTO native_users VALUES(1,'alice','home.example.test','alice@home.example.test')",
        ],
    )
    .await;
    let url = format!("sqlite://{}", path.display());
    (directory, url)
}

fn path_of(directory: &TempDir) -> std::path::PathBuf {
    directory.path().join("accounts.sqlite")
}

#[tokio::test]
async fn sqlite_reads_both_sources_without_changing_the_file() {
    let (directory, url) = fixture().await;
    let path = path_of(&directory);
    let before = std::fs::read(&path).expect("before");
    let rows = read(Driver::Sqlite, &url, "home.example.test", 10)
        .await
        .expect("audit");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.source == AccountSource::Oidc));
    assert!(rows.iter().any(|row| row.source == AccountSource::Native));
    assert_eq!(std::fs::read(path).expect("after"), before);
}

#[tokio::test]
async fn missing_database_is_not_created_and_row_limit_is_incomplete() {
    let (directory, url) = fixture().await;
    let missing = directory.path().join("absent.sqlite");
    assert!(matches!(
        read(
            Driver::Sqlite,
            &format!("sqlite://{}", missing.display()),
            "home.example.test",
            10
        )
        .await,
        Err(AuditError::Connection)
    ));
    assert!(!missing.exists());
    assert!(matches!(
        read(Driver::Sqlite, &url, "home.example.test", 1).await,
        Err(AuditError::Limit)
    ));
}

#[tokio::test]
async fn missing_columns_and_views_cannot_produce_empty_success() {
    for replacement in [
        "CREATE TABLE native_users(id INTEGER PRIMARY KEY)",
        "CREATE VIEW native_users AS SELECT 1 AS id, 'a' AS username, 'home.example.test' AS domain, NULL AS jid_key",
    ] {
        let (directory, url) = fixture().await;
        execute(&path_of(&directory), &["DROP TABLE native_users", replacement]).await;
        assert!(matches!(
            read(Driver::Sqlite, &url, "home.example.test", 10).await,
            Err(AuditError::Schema)
        ));
    }
}

#[tokio::test]
async fn missing_source_null_identity_and_oversize_input_fail_closed() {
    for mutation in [
        "DROP TABLE native_users",
        "UPDATE users SET xmpp_localpart=NULL",
        "UPDATE users SET xmpp_localpart=printf('%05000d',1)",
    ] {
        let (directory, url) = fixture().await;
        execute(&path_of(&directory), &[mutation]).await;
        assert!(read(Driver::Sqlite, &url, "home.example.test", 10)
            .await
            .is_err());
    }
}

fn oidc_row(raw_jid: String) -> StoredRow {
    StoredRow {
        source: "oidc".to_owned(),
        valid_types: true,
        native_id: None,
        raw_jid: Some(raw_jid),
        localpart: Some("a".to_owned()),
        domain: None,
        stored_key: Some("a".to_owned()),
    }
}

#[test]
fn a_row_of_the_wrong_type_discards_the_snapshot() {
    let mut collector = Collector::new("home.example.test", 10);
    collector
        .push(oidc_row("a@home.example.test".to_owned()))
        .expect("a valid row");
    let mut invalid = oidc_row("b@home.example.test".to_owned());
    invalid.valid_types = false;
    assert!(matches!(collector.push(invalid), Err(AuditError::Read)));
}

#[tokio::test]
async fn sqlite_embedded_nul_is_not_truncated_into_a_clean_identity() {
    let (directory, url) = fixture().await;
    execute(
        &path_of(&directory),
        &["UPDATE users SET xmpp_localpart=char(97,0,104,105,100,100,101,110)"],
    )
    .await;
    let rows = read(Driver::Sqlite, &url, "home.example.test", 10)
        .await
        .expect("read original bytes");
    let users: Vec<_> = rows
        .iter()
        .filter(|row| row.source == AccountSource::Oidc)
        .collect();
    assert_eq!(users[0].localpart.as_str(), "a\0hidden");
    let (observations, _) = crate::analysis::accounts(rows);
    assert!(observations.iter().any(|row| !row.findings.is_empty()));
}

#[test]
fn retained_byte_limit_rejects_a_partial_inventory() {
    let mut collector = Collector::new("home.example.test", 10_000);
    let outcome = (0..5000).try_for_each(|_| collector.push(oidc_row("a".repeat(4096))));
    assert!(matches!(outcome, Err(AuditError::Limit)));
}

#[tokio::test]
async fn sqlite_uri_options_cannot_bypass_snapshot_locking() {
    let (_directory, url) = fixture().await;
    for option in ["?immutable=true", "?vfs=unix-none"] {
        assert!(matches!(
            read(
                Driver::Sqlite,
                &format!("{url}{option}"),
                "home.example.test",
                10
            )
            .await,
            Err(AuditError::Configuration)
        ));
    }
}

#[tokio::test]
async fn sqlite_non_text_bytes_fail_closed() {
    let (directory, url) = fixture().await;
    execute(
        &path_of(&directory),
        &["UPDATE users SET xmpp_localpart=x'80'"],
    )
    .await;
    assert!(matches!(
        read(Driver::Sqlite, &url, "home.example.test", 10).await,
        Err(AuditError::Read)
    ));
}

#[tokio::test]
async fn sqlite_plain_path_selection_rejects_replacement_and_decoded_forms() {
    let (directory, url) = fixture().await;
    let selected = super::SqliteSource::inspect(&url).expect("plain existing path");
    let original = path_of(&directory);
    let moved = directory.path().join("moved.sqlite");
    std::fs::rename(&original, &moved).expect("replace owned fixture path");
    std::fs::copy(&moved, &original).expect("new inode at same path");
    assert!(matches!(
        selected.connect().await,
        Err(AuditError::Connection)
    ));
    for invalid in [
        "sqlite://file:accounts.sqlite%3Fimmutable=true",
        "sqlite://%66ile:accounts.sqlite%3fimmutable=true",
        "sqlite://file:accounts.sqlite%253Fimmutable=true",
        "sqlite://relative.sqlite",
        "file:/absolute/accounts.sqlite",
    ] {
        assert!(matches!(
            super::SqliteSource::inspect(invalid),
            Err(AuditError::Configuration)
        ));
    }
}
