use std::path::PathBuf;

use clap::ValueEnum;
use serde::Serialize;
use turso::{Builder, Connection, Value};

use super::model::{
    AccountRow, AccountSource, AuditError, OriginalValue, RecordKey, FIELD_BYTES, RETAINED_BYTES,
};

#[derive(Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    Sqlite,
}

// Projections return byte slices so embedded NUL is not silently truncated
// and invalid UTF-8 is detected here rather than replaced by the engine.
// Runtime SQLite types are checked before trusting any cast. The
// retained-byte checks reject oversized fields and incomplete UTF-8.
const SQLITE_ROWS: &str = "SELECT 'oidc' AS source, (typeof(jid)='text' AND typeof(xmpp_localpart)='text' AND typeof(localpart_key) IN ('text','null')) AS valid_types, NULL AS native_id, substr(CAST(jid AS BLOB),1,4097) AS raw_jid, substr(CAST(xmpp_localpart AS BLOB),1,4097) AS localpart, NULL AS domain, substr(CAST(localpart_key AS BLOB),1,4097) AS stored_key FROM main.users UNION ALL SELECT 'native', (typeof(id)='integer' AND typeof(username)='text' AND typeof(domain)='text' AND typeof(jid_key) IN ('text','null')), id, NULL, substr(CAST(username AS BLOB),1,4097), substr(CAST(domain AS BLOB),1,4097), substr(CAST(jid_key AS BLOB),1,4097) FROM main.native_users LIMIT ";

struct StoredRow {
    source: String,
    valid_types: bool,
    native_id: Option<i64>,
    raw_jid: Option<String>,
    localpart: Option<String>,
    domain: Option<String>,
    stored_key: Option<String>,
}

fn text(value: Value) -> Result<Option<String>, AuditError> {
    match value {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text)),
        // The projections return bytes, so invalid UTF-8 fails here instead
        // of being replaced by the engine's text conversion.
        Value::Blob(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| AuditError::Read),
        _ => Err(AuditError::Read),
    }
}

fn stored_row(row: &turso::Row) -> Result<StoredRow, AuditError> {
    let value = |index: usize| row.get_value(index).map_err(|_| AuditError::Read);
    Ok(StoredRow {
        source: text(value(0)?)?.ok_or(AuditError::Read)?,
        valid_types: matches!(value(1)?, Value::Integer(1)),
        native_id: match value(2)? {
            Value::Null => None,
            Value::Integer(id) => Some(id),
            _ => return Err(AuditError::Read),
        },
        raw_jid: text(value(3)?)?,
        localpart: text(value(4)?)?,
        domain: text(value(5)?)?,
        stored_key: text(value(6)?)?,
    })
}

/// Accumulates audit rows, failing closed on malformed or oversized input.
struct Collector<'a> {
    oidc_domain: &'a str,
    max_rows: u32,
    result: Vec<AccountRow>,
    retained: usize,
}

impl<'a> Collector<'a> {
    fn new(oidc_domain: &'a str, max_rows: u32) -> Self {
        Self {
            oidc_domain,
            max_rows,
            result: Vec::new(),
            retained: 0,
        }
    }

    fn push(&mut self, row: StoredRow) -> Result<(), AuditError> {
        let oidc_domain = self.oidc_domain;
        if !row.valid_types {
            return Err(AuditError::Read);
        }
        if self.result.len() >= self.max_rows as usize {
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
            self.retained = self
                .retained
                .checked_add(value.len())
                .ok_or(AuditError::Limit)?;
            if self.retained > RETAINED_BYTES {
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
        self.result.push(AccountRow {
            source,
            record,
            localpart: OriginalValue::new(localpart),
            domain: OriginalValue::new(row.domain.unwrap_or_else(|| oidc_domain.to_owned())),
            stored_key: row.stored_key.map(OriginalValue::new),
        });
        Ok(())
    }
}

async fn collect_rows(
    mut rows: turso::Rows,
    oidc_domain: &str,
    max_rows: u32,
) -> Result<Vec<AccountRow>, AuditError> {
    let mut collector = Collector::new(oidc_domain, max_rows);
    while let Some(row) = rows.next().await.map_err(|_| AuditError::Read)? {
        collector.push(stored_row(&row)?)?;
    }
    Ok(collector.result)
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
            let (_database, connection) = selected.connect().await?;
            let rows = read_sqlite(&connection, oidc_domain, max_rows).await?;
            selected.verify_identity()?;
            Ok(rows)
        }
    }
}

/// A literal path, never passed through a URL decoder or SQLite's file: URI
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

    async fn connect(&self) -> Result<(turso::Database, Connection), AuditError> {
        let path = self.path.to_str().ok_or(AuditError::Configuration)?;
        let database = Builder::new_local(path)
            .build()
            .await
            .map_err(|_| AuditError::Connection)?;
        let connection = database.connect().map_err(|_| AuditError::Connection)?;
        self.verify_identity()?;
        Ok((database, connection))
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

async fn first_integer(connection: &Connection, statement: &str) -> Result<i64, AuditError> {
    let mut rows = connection
        .query(statement, ())
        .await
        .map_err(|_| AuditError::Schema)?;
    let row = rows
        .next()
        .await
        .map_err(|_| AuditError::Schema)?
        .ok_or(AuditError::Schema)?;
    match row.get_value(0).map_err(|_| AuditError::Schema)? {
        Value::Integer(count) => Ok(count),
        _ => Err(AuditError::Schema),
    }
}

async fn read_sqlite(
    connection: &Connection,
    domain: &str,
    max_rows: u32,
) -> Result<Vec<AccountRow>, AuditError> {
    connection
        .execute("BEGIN", ())
        .await
        .map_err(|_| AuditError::Connection)?;
    let mut tables = connection
        .query("SELECT name, type, substr(sql,1,128) AS definition FROM main.sqlite_schema WHERE name IN ('users','native_users')", ())
        .await
        .map_err(|_| AuditError::Schema)?;
    let mut found = 0;
    while let Some(row) = tables.next().await.map_err(|_| AuditError::Schema)? {
        found += 1;
        let (Ok(Value::Text(kind)), Ok(Value::Text(definition))) =
            (row.get_value(1), row.get_value(2))
        else {
            return Err(AuditError::Schema);
        };
        if kind != "table" || !definition.to_ascii_uppercase().starts_with("CREATE TABLE") {
            return Err(AuditError::Schema);
        }
    }
    drop(tables);
    if found != 2 {
        return Err(AuditError::Schema);
    }
    for (statement, expected) in [
        ("SELECT count(*) FROM pragma_table_info('users') WHERE name IN ('jid','xmpp_localpart','localpart_key') AND upper(type)='TEXT'", 3i64),
        ("SELECT count(*) FROM pragma_table_info('native_users') WHERE (name IN ('username','domain','jid_key') AND upper(type)='TEXT') OR (name='id' AND upper(type)='INTEGER')", 4i64),
    ] {
        if first_integer(connection, statement).await? != expected {
            return Err(AuditError::Schema);
        }
    }
    let statement = format!("{SQLITE_ROWS}{}", i64::from(max_rows) + 1);
    let rows = connection
        .query(&statement, ())
        .await
        .map_err(|_| AuditError::Read)?;
    let result = collect_rows(rows, domain, max_rows).await?;
    connection
        .execute("ROLLBACK", ())
        .await
        .map_err(|_| AuditError::Read)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
