//! Idempotent `CREATE TABLE IF NOT EXISTS` for `spaces_metadata`,
//! mirroring the inbox schema migration shape.
//!
//! A Space is identified by its Spaces service and its node together
//! (`PRIMARY KEY (service_jid, space_node)`), so two tenants' Spaces
//! services can each hold a node of the same name. There is no migration
//! from a table keyed otherwise: such a table fails the owner contract
//! check instead of being rewritten.

use super::{DatabaseSpacesMetadataStore, SpacesMetadataError};
use crate::db::DatabaseDriver;
use crate::db::{DatabaseError, Transaction};

pub(super) async fn initialize(
    store: &DatabaseSpacesMetadataStore,
) -> Result<(), SpacesMetadataError> {
    match store.db.driver() {
        DatabaseDriver::Sqlite => initialize_sqlite(store).await,
        DatabaseDriver::Postgres => {
            crate::spaces_metadata::runtime_attach::initialize_raw_space_store(
                &store.db,
                crate::spaces_metadata::runtime_attach::SpaceStoreKind::SpacesMetadata,
            )
            .await
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))
        }
    }
}

async fn initialize_sqlite(store: &DatabaseSpacesMetadataStore) -> Result<(), SpacesMetadataError> {
    let i64_type = crate::db::i64_sql_type(store.db.driver());
    let sql = create_table_sql("spaces_metadata", i64_type);
    store.execute(&sql, ()).await?;
    store
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_spaces_metadata_created_at \
             ON spaces_metadata (service_jid ASC, created_at ASC, space_node ASC)",
            (),
        )
        .await?;
    store
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_spaces_metadata_space_jid \
             ON spaces_metadata (space_jid)",
            (),
        )
        .await?;
    Ok(())
}

pub(crate) async fn initialize_postgres_in_transaction(
    tx: &mut Transaction<'_>,
    schema: &str,
) -> Result<(), DatabaseError> {
    let table = qualified_relation(schema, "spaces_metadata");
    tx.execute(&create_table_sql(&table, "BIGINT"), ()).await?;
    tx.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS {} ON {table} (service_jid ASC, created_at ASC, space_node ASC)",
            crate::db::physical_attestation::quote_identifier("idx_spaces_metadata_created_at",)
        ),
        (),
    )
    .await?;
    tx.execute(
        &format!(
            "CREATE INDEX IF NOT EXISTS {} ON {table} (space_jid)",
            crate::db::physical_attestation::quote_identifier("idx_spaces_metadata_space_jid",)
        ),
        (),
    )
    .await?;
    Ok(())
}

fn qualified_relation(schema: &str, relation: &str) -> String {
    format!(
        "{}.{}",
        crate::db::physical_attestation::quote_identifier(schema),
        crate::db::physical_attestation::quote_identifier(relation)
    )
}

fn create_table_sql(table_name: &str, i64_type: &str) -> String {
    format!(
        r#"
        CREATE TABLE IF NOT EXISTS {table_name} (
            service_jid TEXT NOT NULL,
            space_node TEXT NOT NULL,
            space_jid TEXT NOT NULL,
            name TEXT NOT NULL,
            description TEXT,
            icon_url TEXT,
            created_at {i64_type} NOT NULL,
            updated_at {i64_type} NOT NULL,
            PRIMARY KEY (service_jid, space_node)
        )
        "#
    )
}
