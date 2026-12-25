//! The consolidated per-tenant baseline schema (ADR-0022).
//!
//! [`TENANT_BASELINE_SQL`] holds the final shape of every tenant-local table as
//! plain `CREATE` statements. Feed it to
//! [`build_template`](crate::tenant_db::build_template) with
//! [`TENANT_SCHEMA_VERSION`] once, provision each tenant database as a copy of
//! the template, and open tenants with
//! `TenantDbOptions::with_expected_schema_version(TENANT_SCHEMA_VERSION)`.
//!
//! Opening a database stamped with an older version applies the steps of
//! [`TENANT_MIGRATIONS`] in order until it reaches the expected version.
//!
//! Any change to `sql/tenant_baseline.sql` must bump [`TENANT_SCHEMA_VERSION`]
//! and add the migration that turns the previous baseline into the new one.

/// DDL, indexes, triggers and singleton seed rows of a tenant database.
pub const TENANT_BASELINE_SQL: &str = include_str!("../sql/tenant_baseline.sql");

/// Version stamped into a template's `schema_version` row.
pub const TENANT_SCHEMA_VERSION: i64 = 21;

/// One forward step of the tenant schema: the `;`-separated statements that
/// turn a database at version `from` into one at version `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantMigration {
    pub from: i64,
    pub to: i64,
    pub sql: &'static str,
}

/// Every tenant schema migration, ordered by `from`. Each step is applied in
/// its own write transaction together with the `schema_version` update.
pub const TENANT_MIGRATIONS: &[TenantMigration] = &[
    TenantMigration {
        from: 1,
        to: 2,
        sql: include_str!("../sql/migrations/0001_to_0002.sql"),
    },
    TenantMigration {
        from: 2,
        to: 3,
        sql: include_str!("../sql/migrations/0002_to_0003.sql"),
    },
    TenantMigration {
        from: 3,
        to: 4,
        sql: include_str!("../sql/migrations/0003_to_0004.sql"),
    },
    TenantMigration {
        from: 4,
        to: 5,
        sql: include_str!("../sql/migrations/0004_to_0005.sql"),
    },
    TenantMigration {
        from: 5,
        to: 6,
        sql: include_str!("../sql/migrations/0005_to_0006.sql"),
    },
    TenantMigration {
        from: 6,
        to: 7,
        sql: include_str!("../sql/migrations/0006_to_0007.sql"),
    },
    TenantMigration {
        from: 7,
        to: 8,
        sql: include_str!("../sql/migrations/0007_to_0008.sql"),
    },
    TenantMigration {
        from: 8,
        to: 9,
        sql: include_str!("../sql/migrations/0008_to_0009.sql"),
    },
    TenantMigration {
        from: 9,
        to: 10,
        sql: include_str!("../sql/migrations/0009_to_0010.sql"),
    },
    TenantMigration {
        from: 10,
        to: 11,
        sql: include_str!("../sql/migrations/0010_to_0011.sql"),
    },
    TenantMigration {
        from: 11,
        to: 12,
        sql: include_str!("../sql/migrations/0011_to_0012.sql"),
    },
    TenantMigration {
        from: 12,
        to: 13,
        sql: include_str!("../sql/migrations/0012_to_0013.sql"),
    },
    TenantMigration {
        from: 13,
        to: 14,
        sql: include_str!("../sql/migrations/0013_to_0014.sql"),
    },
    TenantMigration {
        from: 14,
        to: 15,
        sql: include_str!("../sql/migrations/0014_to_0015.sql"),
    },
    TenantMigration {
        from: 15,
        to: 16,
        sql: include_str!("../sql/migrations/0015_to_0016.sql"),
    },
    TenantMigration {
        from: 16,
        to: 17,
        sql: include_str!("../sql/migrations/0016_to_0017.sql"),
    },
    TenantMigration {
        from: 17,
        to: 18,
        sql: include_str!("../sql/migrations/0017_to_0018.sql"),
    },
    TenantMigration {
        from: 18,
        to: 19,
        sql: include_str!("../sql/migrations/0018_to_0019.sql"),
    },
    TenantMigration {
        from: 19,
        to: 20,
        sql: include_str!("../sql/migrations/0019_to_0020.sql"),
    },
    TenantMigration {
        from: 20,
        to: 21,
        sql: include_str!("../sql/migrations/0020_to_0021.sql"),
    },
];

/// The steps that lead from `from` to `to`, or `None` when no contiguous
/// chain of `migrations` connects them.
#[must_use]
pub fn migration_chain(
    migrations: &[TenantMigration],
    from: i64,
    to: i64,
) -> Option<Vec<TenantMigration>> {
    let mut chain = Vec::new();
    let mut current = from;
    while current < to {
        let step = migrations
            .iter()
            .find(|m| m.from == current && m.to > current && m.to <= to)?;
        chain.push(*step);
        current = step.to;
    }
    (current == to).then_some(chain)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEPS: &[TenantMigration] = &[
        TenantMigration {
            from: 1,
            to: 2,
            sql: "",
        },
        TenantMigration {
            from: 2,
            to: 3,
            sql: "",
        },
        TenantMigration {
            from: 4,
            to: 5,
            sql: "",
        },
    ];

    #[test]
    fn the_shipped_chain_reaches_the_current_version_from_one() {
        let chain = migration_chain(TENANT_MIGRATIONS, 1, TENANT_SCHEMA_VERSION).expect("chain");
        assert_eq!(
            chain.len(),
            usize::try_from(TENANT_SCHEMA_VERSION - 1).expect("len")
        );
    }

    #[test]
    fn chains_follow_contiguous_steps_only() {
        assert_eq!(migration_chain(STEPS, 3, 3), Some(Vec::new()));
        assert_eq!(
            migration_chain(STEPS, 1, 3).map(|c| c.len()),
            Some(2),
            "1 -> 2 -> 3"
        );
        assert_eq!(migration_chain(STEPS, 1, 5), None, "no step from 3");
        assert_eq!(migration_chain(STEPS, 6, 7), None);
    }
}
