//! Tenant files: the real baseline template, one provisioned copy per tenant,
//! seeded with SM streams and sessions.

use std::path::{Path, PathBuf};
use std::time::Duration;

use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{
    build_template, provision_from_template, TenantDb, TenantDbError, TenantDbOptions, TenantValue,
};

use crate::cli::Args;
use crate::shape::{seed_session_params, seed_stream_ids, SEED_SESSION_SQL, SEED_STREAM_SQL};

pub fn options(args: &Args) -> TenantDbOptions {
    TenantDbOptions::default()
        .with_expected_schema_version(TENANT_SCHEMA_VERSION)
        .with_group_commit_max(args.group_commit_max)
        .with_group_commit_budget(Duration::from_millis(args.group_commit_budget_ms))
}

/// Build the template once and open `args.tenants` seeded tenant databases.
pub async fn open_tenants(args: &Args, root: &Path) -> Result<Vec<TenantDb>, TenantDbError> {
    let template: PathBuf = root.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION).await?;
    let mut dbs = Vec::with_capacity(args.tenants);
    for i in 0..args.tenants {
        let path = root.join(format!("tenant-{i:04}.db"));
        provision_from_template(&template, &path).await?;
        let db = TenantDb::open(&path, options(args)).await?;
        seed(&db, args.seed_rows).await?;
        db.checkpoint().await?;
        dbs.push(db);
    }
    Ok(dbs)
}

async fn seed(db: &TenantDb, rows: u64) -> Result<(), TenantDbError> {
    db.transaction(move |tx| {
        for stream in 0..rows {
            let (sm_id, stream_id) = seed_stream_ids(stream);
            tx.execute(
                SEED_STREAM_SQL,
                vec![TenantValue::Text(sm_id), TenantValue::Text(stream_id)],
            )?;
            tx.execute(SEED_SESSION_SQL, seed_session_params(stream))?;
        }
        Ok::<(), TenantDbError>(())
    })
    .await
}
