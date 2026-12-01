use sha2::{Digest, Sha256};

use super::Migration;

/// Stable checksum for the SQL payload a migration executes.
pub fn migration_checksum(migration: &Migration) -> String {
    hex::encode(Sha256::digest(migration.sql_sqlite.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::migration_checksum;
    use crate::db::migrations::Migration;
    use crate::db::DatabaseDriver;

    #[test]
    fn checksum_matches_golden_sha256() {
        let migration = Migration {
            version: 42,
            description: "test migration".to_string(),
            sql_sqlite: "CREATE TABLE demo (id INTEGER);",
        };

        assert_eq!(
            migration_checksum(&migration),
            "221b3d0c3f1e3eeee3988956e112ec8b8c844000b2180695379c05dd85b2c995"
        );
    }

    #[test]
    fn checksum_ignores_metadata() {
        let baseline = Migration {
            version: 42,
            description: "baseline".to_string(),
            sql_sqlite: "CREATE TABLE demo (id INTEGER);",
        };
        let metadata_changed = Migration {
            version: 999,
            description: "changed metadata".to_string(),
            sql_sqlite: "CREATE TABLE demo (id INTEGER);",
        };
        let sql_changed = Migration {
            version: 999,
            description: "changed metadata".to_string(),
            sql_sqlite: "ALTER TABLE demo ADD COLUMN note TEXT;",
        };

        assert_eq!(
            migration_checksum(&baseline),
            migration_checksum(&metadata_changed)
        );
        assert_ne!(
            migration_checksum(&baseline),
            migration_checksum(&sql_changed)
        );
    }
}
