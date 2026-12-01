use futures::stream;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{Connection, Row};
use tempfile::TempDir;

use super::{Driver, StoredRow};
use crate::model::{AccountSource, AuditError};

async fn fixture() -> (TempDir, String) {
    let directory = tempfile::tempdir().expect("fixture dir");
    let path = directory.path().join("accounts.sqlite");
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let mut connection = SqliteConnection::connect_with(&options)
        .await
        .expect("fixture connection");
    for sql in [
        "CREATE TABLE users(jid TEXT PRIMARY KEY, xmpp_localpart TEXT, localpart_key TEXT)",
        "CREATE TABLE native_users(id INTEGER PRIMARY KEY, username TEXT, domain TEXT, jid_key TEXT)",
        "INSERT INTO users VALUES('alice@home.example.test','alice','alice')",
        "INSERT INTO native_users VALUES(1,'alice','home.example.test','alice@home.example.test')",
    ] { sqlx::query(sql).execute(&mut connection).await.expect("fixture statement"); }
    connection.close().await.expect("close fixture");
    let url = format!("sqlite://{}", path.display());
    (directory, url)
}

#[tokio::test]
async fn sqlite_audit_connection_rejects_writes() {
    let (_directory, url) = fixture().await;
    let options: SqliteConnectOptions = url.parse().expect("options");
    let mut connection =
        SqliteConnection::connect_with(&options.read_only(true).create_if_missing(false))
            .await
            .expect("read only");
    assert!(sqlx::query("DELETE FROM main.users")
        .execute(&mut connection)
        .await
        .is_err());
    let count = sqlx::query("SELECT count(*) AS count FROM main.users")
        .fetch_one(&mut connection)
        .await
        .expect("read");
    assert_eq!(count.get::<i64, _>("count"), 1);
}
