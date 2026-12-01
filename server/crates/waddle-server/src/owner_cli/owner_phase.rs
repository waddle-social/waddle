//! `owner-phase`: prepare every schema the restricted runtime attaches to.

use uuid::Uuid;

use crate::config::{host_grant_restore_epoch_from_env, session_key_from_env, LineageConfig};
use crate::db::runtime_startup::database_identity_json;
use crate::db::{Database, DatabaseError};
use crate::server::runtime_owner::{
    prepare_restricted_runtime_owner, RestrictedRuntimeOwnerError, RestrictedRuntimeOwnerPlan,
};

use super::args::OwnerPhaseArgs;
use super::connection::open_owner;
use super::error::OwnerCliError;
use super::output::write_output;

pub(super) async fn run(args: OwnerPhaseArgs) -> Result<(), OwnerCliError> {
    let lineage = LineageConfig::from_env()
        .map_err(|error| OwnerCliError::Configuration(error.to_string()))?;
    if lineage.deployment_uuid.is_none() {
        return Err(OwnerCliError::Configuration(
            "WADDLE_DEPLOYMENT_UUID is required".to_owned(),
        ));
    }
    let session_key = session_key_from_env().map_err(OwnerCliError::Configuration)?;
    let host_grant_restore_epoch =
        host_grant_restore_epoch_from_env().map_err(OwnerCliError::Configuration)?;
    // Generated per run: with it the phase tells its own sessions from every
    // other client's, including another session of this login.
    let application_name = format!("waddle-owner-{}", Uuid::new_v4().simple());
    let plan = RestrictedRuntimeOwnerPlan {
        lineage,
        migrator: args.connection.migrator_login.clone(),
        schema_owner: args.connection.schema_owner.clone(),
        runtime: args.roles.runtime_login.clone(),
        attestation_definer: args.roles.attestor_definer_role.clone(),
        vapid_root_key: session_key.into_bytes(),
        host_grant_restore_epoch,
    };

    let owner = open_owner(&args.connection, &application_name).await?;
    let evidence = match prepare_restricted_runtime_owner(&owner, &plan).await {
        Ok(evidence) => evidence,
        Err(RestrictedRuntimeOwnerError::KeypoolActivationPending) => {
            return Err(OwnerCliError::KeypoolActivationPending {
                activation: pending_activation(&owner).await,
            });
        }
        Err(error) => {
            if not_exclusive(&error) {
                report_other_sessions(&owner, &application_name).await;
            }
            return Err(OwnerCliError::OwnerPhase(error));
        }
    };

    let identity =
        database_identity_json(evidence.attested_lineage()).map_err(OwnerCliError::Handoff)?;
    if let Some(path) = &args.identity_output {
        write_output(path, &identity)?;
    }
    println!("{identity}");
    eprintln!("owner phase complete: every schema is prepared and the runtime role is granted");
    Ok(())
}

/// When the pending generation can be activated, on the database clock.
async fn pending_activation(owner: &Database) -> String {
    let read = async {
        let connection = owner.guard().await?;
        let mut rows = connection
            .query(
                "SELECT pg_catalog.to_char(activation_after AT TIME ZONE 'UTC', \
                          'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                        GREATEST(0, pg_catalog.ceil(pg_catalog.date_part('epoch', \
                          activation_after - pg_catalog.now())))::bigint \
                   FROM clustering_keypool WHERE singleton",
                (),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok::<_, DatabaseError>(Some((row.get::<String>(0)?, row.get::<i64>(1)?))),
            None => Ok(None),
        }
    };
    match read.await {
        Ok(Some((at, seconds))) => format!(
            "run owner-phase again after {at} (in {seconds} s on the database clock), once no \
             keypair slot is leased; the server refuses to start until that run succeeds"
        ),
        Ok(None) | Err(_) => {
            "run owner-phase again after the activation delay; the activation time could not be \
             read"
                .to_owned()
        }
    }
}

fn not_exclusive(error: &RestrictedRuntimeOwnerError) -> bool {
    matches!(
        error,
        RestrictedRuntimeOwnerError::DatabaseNotExclusive { .. }
    )
}

/// Name the sessions and prepared transactions that made the database
/// non-exclusive, as far as this login may see them.
async fn report_other_sessions(owner: &Database, application_name: &str) {
    let read = async {
        let connection = owner.guard().await?;
        let mut rows = connection
            .query(
                "SELECT 'session pid=' || activity.pid::text \
                        || ' login=' || activity.usename::text \
                        || ' application_name=' \
                        || pg_catalog.quote_literal(COALESCE(activity.application_name, '')) \
                        || ' client=' || COALESCE(pg_catalog.host(activity.client_addr), 'local') \
                        || ' state=' || COALESCE(activity.state, 'unknown') \
                   FROM pg_catalog.pg_stat_activity activity \
                  WHERE activity.datname = pg_catalog.current_database() \
                    AND activity.pid <> pg_catalog.pg_backend_pid() \
                    AND activity.usename IS NOT NULL \
                    AND (activity.backend_type IS NULL \
                      OR activity.backend_type = 'client backend') \
                    AND NOT (activity.usename = session_user \
                      AND activity.application_name = ?) \
                 UNION ALL \
                 SELECT 'prepared transaction gid=' || pg_catalog.quote_literal(prepared.gid) \
                        || ' owner=' || prepared.owner::text \
                   FROM pg_catalog.pg_prepared_xacts prepared \
                  WHERE prepared.database = pg_catalog.current_database()",
                crate::db_params![application_name],
            )
            .await?;
        let mut lines = Vec::new();
        while let Some(row) = rows.next().await? {
            lines.push(row.get::<String>(0)?);
        }
        Ok::<_, DatabaseError>(lines)
    };
    match read.await {
        Ok(lines) => {
            for line in lines {
                eprintln!("  other {line}");
            }
        }
        Err(error) => eprintln!("  the other sessions could not be listed: {error}"),
    }
}
