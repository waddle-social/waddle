//! `waddle-server migrate-control-db`: the offline copy of the deployment's
//! `control.db` (SQLite) into one Turso file per tenant (ADR-0022, "Data
//! migration").
//!
//! A row's tenant comes from the domain of a JID it carries, or from an owner
//! row that carries one, never from a `tenant_id` column. The one exception
//! is the last-resort [`catalog::Rule::TenantScope`] of the few tables that
//! have neither a JID nor an owner; it reads the column as a domain. Each
//! table has a catalog entry ([`catalog::CATALOG`]) saying how its rows find
//! their tenant, or that the table is dropped.
//!
//! The run reads `control.db` read-only from one snapshot and writes each
//! tenant file in one transaction, commits them only after every destination
//! table was counted against what was written, and fails on any difference.
//! Each tenant file is enrolled in lineage under `--deployment-uuid` before
//! its copy transaction begins, and after the commits every file is reopened
//! and passed through `verify_tenant`, as startup does; the report carries
//! each tenant's lineage UUID.
//!
//! It never opens a live tenant file: opening a file a server owns fails, and
//! `control.db` is refused while it holds an unexpired serving lease. Once a
//! tenant file takes writes, `control.db` is stale for it: there is no way
//! back.

pub mod catalog;
mod destination;
mod engine;
mod error;
mod schema;
mod source;
mod tenants;

use std::path::PathBuf;

use clap::Args;

use crate::db::lineage::DeploymentUuid;

pub use engine::{migrate, MigrateOptions, Report, TableReport};
pub use error::MigrateError;
pub use schema::BaselineSchema;
pub use tenants::{domain_of, TenantMap, TenantMapSpec};

/// Arguments of `migrate-control-db`.
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// The deployment's `control.db` (SQLite). The server must be stopped.
    #[arg(long, value_name = "FILE")]
    control_db: PathBuf,
    /// The directory of the tenant files (`<tenant>.db`).
    #[arg(long, value_name = "DIR")]
    data_dir: PathBuf,
    /// A tenant of the deployment: its id is its account domain, and it
    /// serves `muc.`, `spaces.`, `upload.`, `community.`, `extensions.` and
    /// `push.` under it. Repeat for each tenant.
    #[arg(long = "tenant", value_name = "ID", required = true)]
    tenants: Vec<String>,
    /// The deployment's default tenant (added to the tenants when absent).
    #[arg(long, value_name = "ID")]
    default_tenant: String,
    /// The default tenant's MUC domain when it is not `muc.<tenant>`
    /// (`WADDLE_MUC_DOMAIN`).
    #[arg(long, value_name = "DOMAIN")]
    muc_domain: Option<String>,
    /// The default tenant's Spaces service domain when it is not
    /// `spaces.<tenant>` (`WADDLE_SPACES_JID`).
    #[arg(long, value_name = "DOMAIN")]
    spaces_domain: Option<String>,
    /// An extra domain and the tenant that serves it, `DOMAIN=TENANT`.
    #[arg(long = "domain", value_name = "DOMAIN=TENANT", value_parser = parse_alias)]
    domains: Vec<(String, String)>,
    /// Put rows that no rule places in this tenant instead of failing. Look
    /// at what `--dry-run` reports first.
    #[arg(long, value_name = "ID")]
    unattributed_tenant: Option<String>,
    /// A tenant file that already holds data is refused. With this, it is
    /// moved aside (`<file>.replaced-<time>`, never deleted) and a fresh file
    /// is migrated into its place.
    #[arg(long)]
    force_empty_check: bool,
    /// Do not refuse a `control.db` that holds an unexpired serving lease.
    #[arg(long)]
    assume_server_stopped: bool,
    /// Place and count every row, write nothing.
    #[arg(long)]
    dry_run: bool,
    /// The deployment's `WADDLE_DEPLOYMENT_UUID`. Every tenant file is
    /// enrolled in lineage under it, so the server starts on the migrated
    /// files without `WADDLE_DB_LINEAGE_ACTION`.
    #[arg(long, value_name = "UUID", value_parser = parse_deployment_uuid)]
    deployment_uuid: DeploymentUuid,
}

fn parse_deployment_uuid(value: &str) -> Result<DeploymentUuid, String> {
    value
        .parse::<DeploymentUuid>()
        .map_err(|error| error.to_string())
}

fn parse_alias(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((domain, tenant)) if !domain.is_empty() && !tenant.is_empty() => {
            Ok((domain.to_owned(), tenant.to_owned()))
        }
        _ => Err("expected DOMAIN=TENANT".to_owned()),
    }
}

impl From<MigrateArgs> for MigrateOptions {
    fn from(args: MigrateArgs) -> Self {
        Self {
            control_db: args.control_db,
            data_dir: args.data_dir,
            tenants: TenantMapSpec {
                tenants: args.tenants,
                default_tenant: args.default_tenant,
                muc_domain: args.muc_domain,
                spaces_domain: args.spaces_domain,
                aliases: args.domains,
            },
            unattributed_tenant: args.unattributed_tenant,
            force_empty_check: args.force_empty_check,
            assume_server_stopped: args.assume_server_stopped,
            dry_run: args.dry_run,
            deployment_uuid: args.deployment_uuid,
        }
    }
}

/// Run the subcommand and print its report as JSON.
pub async fn run(args: MigrateArgs) -> Result<(), MigrateError> {
    let report = migrate(&args.into()).await?;
    let json = serde_json::to_string_pretty(&report)
        .map_err(|error| MigrateError::Internal(format!("report: {error}")))?;
    println!("{json}");
    if report.dry_run {
        eprintln!("dry run: nothing was written");
    }
    Ok(())
}
