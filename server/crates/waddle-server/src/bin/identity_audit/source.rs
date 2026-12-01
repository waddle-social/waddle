use std::path::PathBuf;

use clap::ValueEnum;
use futures::future::ready;
use futures::{TryStream, TryStreamExt};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{ConnectOptions, Connection, FromRow, Row};

use super::model::{
    AccountRow, AccountSource, AuditError, OriginalValue, RecordKey, FIELD_BYTES, RETAINED_BYTES,
};

#[derive(Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    Sqlite,
}

// Projections use byte slices so embedded NUL is not silently truncated.
// Runtime SQLite types are checked before trusting any cast. The
// retained-byte checks reject oversized fields and incomplete UTF-8.
const SQLITE_ROWS: &str = "SELECT 'oidc' AS source, (typeof(jid)='text' AND typeof(xmpp_localpart)='text' AND typeof(localpart_key) IN ('text','null')) AS valid_types, NULL AS native_id, CAST(substr(CAST(jid AS BLOB),1,4097) AS TEXT) AS raw_jid, CAST(substr(CAST(xmpp_localpart AS BLOB),1,4097) AS TEXT) AS localpart, NULL AS domain, CAST(substr(CAST(localpart_key AS BLOB),1,4097) AS TEXT) AS stored_key FROM main.users UNION ALL SELECT 'native', (typeof(id)='integer' AND typeof(username)='text' AND typeof(domain)='text' AND typeof(jid_key) IN ('text','null')), id, NULL, CAST(substr(CAST(username AS BLOB),1,4097) AS TEXT), CAST(substr(CAST(domain AS BLOB),1,4097) AS TEXT), CAST(substr(CAST(jid_key AS BLOB),1,4097) AS TEXT) FROM main.native_users LIMIT ?";

#[derive(FromRow)]
struct StoredRow {
    source: String,
    valid_types: bool,
    native_id: Option<i64>,
    raw_jid: Option<String>,
    localpart: Option<String>,
    domain: Option<String>,
    stored_key: Option<String>,
}

async fn collect_rows(
    mut rows: impl TryStream<Ok = StoredRow, Error = AuditError> + Unpin,
    oidc_domain: &str,
    max_rows: u32,
) -> Result<Vec<AccountRow>, AuditError> {
    let mut result = Vec::new();
    let mut retained = 0usize;
    while let Some(row) = rows.try_next().await? {
        if !row.valid_types {
            return Err(AuditError::Read);
        }
        if result.len() >= max_rows as usize {
            return Err(AuditError::Limit);
        }
        let localpart = row.localpart.ok_or(AuditError::Read)?;
        let domain = row.domain.as_deref().unwrap_or(oidc_domain);
        for value in [
            Some(localpart.as_str()),
            Some(domain),
            row.raw_jid.as_deref(),
            row.stored_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if value.len() > FIELD_BYTES {
                return Err(AuditError::Limit);
            }
            retained = retained.checked_add(value.len()).ok_or(AuditError::Limit)?;
            if retained > RETAINED_BYTES {
                return Err(AuditError::Limit);
            }
        }
        let (source, record) = match row.source.as_str() {
            "oidc" if row.domain.is_none() && row.native_id.is_none() => (
                AccountSource::Oidc,
                RecordKey::Oidc(OriginalValue::new(row.raw_jid.ok_or(AuditError::Read)?)),
            ),
            "native" if row.domain.is_some() && row.raw_jid.is_none() => (
                AccountSource::Native,
                RecordKey::Native(row.native_id.ok_or(AuditError::Read)?),
            ),
            _ => return Err(AuditError::Read),
        };
        result.push(AccountRow {
            source,
            record,
            localpart: OriginalValue::new(localpart),
            domain: OriginalValue::new(row.domain.unwrap_or_else(|| oidc_domain.to_owned())),
            stored_key: row.stored_key.map(OriginalValue::new),
        });
    }
    Ok(result)
}

pub async fn read(
    driver: Driver,
    url: &str,
    oidc_domain: &str,
    max_rows: u32,
) -> Result<Vec<AccountRow>, AuditError> {
    match driver {
        Driver::Sqlite => {
            let selected = SqliteSource::inspect(url)?;
            let mut connection = selected.connect().await?;
            let rows = read_sqlite(&mut connection, oidc_domain, max_rows).await?;
            selected.verify_identity()?;
            Ok(rows)
        }
    }
}

/// A literal path, never passed through SQLx's URL decoder or SQLite's file: URI
/// parser. The operator must control this path and its filesystem administration.
struct SqliteSource {
    path: PathBuf,
    identity: (u64, u64),
}

impl SqliteSource {
    fn inspect(url: &str) -> Result<Self, AuditError> {
        let path = url
            .strip_prefix("sqlite://")
            .filter(|path| path.starts_with('/'))
            .ok_or(AuditError::Configuration)?;
        if path.contains(['%', '?', '#', '\0']) {
            return Err(AuditError::Configuration);
        }
        let path = std::fs::canonicalize(path).map_err(|_| AuditError::Connection)?;
        let plain = path.to_str().ok_or(AuditError::Configuration)?;
        if !plain.starts_with('/') || plain.contains(['%', '?', '#', '\0']) {
            return Err(AuditError::Configuration);
        }
        let identity = file_identity(&path)?;
        Ok(Self { path, identity })
    }

    fn verify_identity(&self) -> Result<(), AuditError> {
        if file_identity(&self.path)? != self.identity {
            return Err(AuditError::Connection);
        }
        Ok(())
    }

    async fn connect(&self) -> Result<SqliteConnection, AuditError> {
        let options = SqliteConnectOptions::new()
            .filename(&self.path)
            .read_only(true)
            .create_if_missing(false)
            .immutable(false)
            .pragma("query_only", "ON")
            .disable_statement_logging();
        let connection = SqliteConnection::connect_with(&options)
            .await
            .map_err(|_| AuditError::Connection)?;
        self.verify_identity()?;
        Ok(connection)
    }
}

#[cfg(unix)]
fn file_identity(path: &std::path::Path) -> Result<(u64, u64), AuditError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.metadata().map_err(|_| AuditError::Connection)?;
    if !metadata.is_file() {
        return Err(AuditError::Connection);
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &std::path::Path) -> Result<(u64, u64), AuditError> {
    Err(AuditError::Configuration)
}

async fn read_sqlite(
    connection: &mut SqliteConnection,
    domain: &str,
    max_rows: u32,
) -> Result<Vec<AccountRow>, AuditError> {
    let mut transaction = connection
        .begin()
        .await
        .map_err(|_| AuditError::Connection)?;
    let tables = sqlx::query("SELECT name, type, substr(sql,1,128) AS definition FROM main.sqlite_schema WHERE name IN ('users','native_users')")
        .fetch_all(&mut *transaction).await.map_err(|_| AuditError::Schema)?;
    if tables.len() != 2 {
        return Err(AuditError::Schema);
    }
    for row in tables {
        let kind: &str = row.try_get("type").map_err(|_| AuditError::Schema)?;
        let definition: &str = row.try_get("definition").map_err(|_| AuditError::Schema)?;
        if kind != "table" || !definition.to_ascii_uppercase().starts_with("CREATE TABLE") {
            return Err(AuditError::Schema);
        }
    }
    for (statement, expected) in [
        ("SELECT count(*) FROM pragma_table_info('users','main') WHERE name IN ('jid','xmpp_localpart','localpart_key') AND upper(type)='TEXT'", 3i64),
        ("SELECT count(*) FROM pragma_table_info('native_users','main') WHERE (name IN ('username','domain','jid_key') AND upper(type)='TEXT') OR (name='id' AND upper(type)='INTEGER')", 4i64),
    ] {
        let count: i64 = sqlx::query_scalar(statement).fetch_one(&mut *transaction).await.map_err(|_| AuditError::Schema)?;
        if count != expected { return Err(AuditError::Schema); }
    }
    let rows = sqlx::query_as::<_, StoredRow>(SQLITE_ROWS)
        .bind(i64::from(max_rows) + 1)
        .fetch(&mut *transaction)
        .map_err(|_| AuditError::Read);
    let result = collect_rows(rows, domain, max_rows).await?;
    transaction.rollback().await.map_err(|_| AuditError::Read)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
