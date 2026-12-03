//! Operator subcommands of the `waddle-server` binary.
//!
//! - `account retire` retires an account, so that its JID is never issued
//!   again (`auth::retirement`, ADR-0020 D8). It records the JID in the
//!   ledger of retired JIDs and removes the account, then asks every serving
//!   server to end the account's open sessions and waits for their
//!   acknowledgements (`auth::session_endings`), and finally removes the
//!   messages the account's offline store keeps under other spellings of its
//!   JID (`auth::retirement::sweep_offline_spellings`). The retirement stands
//!   whatever follows: a run whose sweep did not complete exits as failed,
//!   one that is not confirmed by every serving server exits as pending, and
//!   running it again does both again.
//!
//! A subcommand adopts no listeners, binds no socket, starts no telemetry
//! exporter and reads no serving configuration. Results go to standard
//! output and diagnostics to standard error.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use jid::BareJid;
use serde_json::{json, Value};

use crate::auth::retirement::{
    retire_account, sweep_offline_spellings, OfflineSweepError, RetireAccountError,
};
use crate::auth::session_endings::{
    await_session_endings, prune_session_endings, request_session_ending, ReplicaEnding,
    SessionEndingError, SessionEndingReport, SESSION_ENDING_LAPSE_GRACE, SESSION_ENDING_LEASE_TTL,
};
use crate::db::{
    select_schema_baseline_from_env, Database, DatabaseConfig, DatabaseDriver, DatabaseError,
};

/// How a subcommand ended, as its process exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    /// The subcommand completed.
    Success,
    /// The database returned an error or an outcome is unknown.
    Failed,
    /// The arguments or the environment are incomplete or invalid. Nothing
    /// was sent to the database.
    Usage,
    /// The account is retired, and a serving server has not confirmed ending
    /// its sessions within the wait: run the subcommand again later.
    Pending,
}

impl ExitStatus {
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Failed => 1,
            Self::Usage => 2,
            Self::Pending => 3,
        }
    }
}

/// Why a subcommand did not complete.
#[derive(Debug, thiserror::Error)]
pub enum OperatorCliError {
    #[error("{0}")]
    Configuration(String),
    #[error("could not open the database")]
    Connect(#[source] DatabaseError),
    #[error("control.db was not migrated")]
    Migration(#[source] crate::migrate_control_db::MigrateError),
    #[error("the account was not retired")]
    Retirement(#[source] RetireAccountError),
    /// The account is retired; the messages its offline store keeps under
    /// other spellings of its JID were not all removed.
    #[error(
        "the account is retired, and the messages its offline store keeps under other \
         spellings of its JID were not all removed: run the command again"
    )]
    OfflineSweep(#[source] OfflineSweepError),
    /// The account is retired; ending its open sessions could not be
    /// requested, or the servers' acknowledgements could not be read.
    #[error(
        "the account is retired, and ending its open sessions did not complete: run the \
         command again"
    )]
    SessionEnding(#[source] SessionEndingError),
    /// The account is retired; `pending` serving servers have not confirmed
    /// ending its sessions within the wait.
    #[error(
        "the account is retired, and {pending} serving server(s) have not confirmed ending \
         its sessions: run the command again"
    )]
    SessionsUnconfirmed { pending: usize },
}

impl OperatorCliError {
    pub fn exit_status(&self) -> ExitStatus {
        match self {
            Self::Configuration(_)
            | Self::Migration(crate::migrate_control_db::MigrateError::Usage(_))
            | Self::Retirement(RetireAccountError::NotAnAccountJid) => ExitStatus::Usage,
            Self::Connect(_)
            | Self::Migration(_)
            | Self::Retirement(
                RetireAccountError::Database(_) | RetireAccountError::BoundsUnproven,
            )
            | Self::OfflineSweep(_)
            | Self::SessionEnding(_) => ExitStatus::Failed,
            Self::SessionsUnconfirmed { .. } => ExitStatus::Pending,
        }
    }

    fn report(&self) {
        let label = match self.exit_status() {
            ExitStatus::Pending => "pending",
            ExitStatus::Success | ExitStatus::Failed | ExitStatus::Usage => "error",
        };
        eprintln!("{label}: {self}");
        let mut cause = self.source();
        while let Some(error) = cause {
            eprintln!("  caused by: {error}");
            cause = error.source();
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "waddle-server",
    version,
    about = "Waddle XMPP server. Without arguments the server starts; with arguments an \
             operator subcommand runs to completion and exits."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Act on an account of this deployment
    Account(AccountArgs),
    /// Copy a stopped deployment's control.db into one Turso file per tenant
    /// (ADR-0022)
    MigrateControlDb(crate::migrate_control_db::MigrateArgs),
}

#[derive(Debug, Args)]
struct AccountArgs {
    #[command(subcommand)]
    action: AccountAction,
}

#[derive(Debug, Subcommand)]
enum AccountAction {
    /// Retire an account: its JID is recorded as retired and never issued
    /// again, its account rows are removed, and every serving server ends
    /// its open sessions
    Retire {
        /// The account's bare JID
        #[arg(long, value_name = "JID", value_parser = parse_bare_jid)]
        jid: BareJid,
        /// The server's SQLite database file
        #[arg(long, value_name = "FILE")]
        sqlite_database: PathBuf,
        /// Seconds to wait for the serving servers to confirm ending the
        /// account's open sessions (at most 600)
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = DEFAULT_SESSION_WAIT_SECONDS,
            value_parser = clap::value_parser!(u64).range(..=MAX_SESSION_WAIT_SECONDS)
        )]
        session_wait: u64,
    },
}

/// How long `account retire` waits for the serving servers by default:
/// longer than a server takes to close a stream that does not answer (10
/// s), and than the command takes to decide that a stopped server's lease
/// lapsed (its lifetime and the grace beyond it).
const DEFAULT_SESSION_WAIT_SECONDS: u64 = 30;

const _: () = assert!(
    DEFAULT_SESSION_WAIT_SECONDS
        > SESSION_ENDING_LEASE_TTL.as_secs() + SESSION_ENDING_LAPSE_GRACE.as_secs()
);

/// The longest `account retire` may be told to wait. A server that has not
/// confirmed by then is reported `pending`, and running the command again
/// asks again.
const MAX_SESSION_WAIT_SECONDS: u64 = 600;

fn parse_bare_jid(value: &str) -> Result<BareJid, &'static str> {
    value.parse().map_err(|_| "expected a bare JID")
}

/// Parse the process arguments, run the named subcommand to completion and
/// return the process exit code. Usage errors and `--help` are printed by
/// the parser.
pub fn run_from_args() -> i32 {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // Printing fails only when the standard streams are closed.
            let _ = error.print();
            return error.exit_code();
        }
    };
    // What migrations do with a database the retired migration history
    // built is chosen once, before any step connects.
    if let Err(message) = select_schema_baseline_from_env() {
        eprintln!("error: {message}");
        return ExitStatus::Usage.code();
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: could not build the async runtime: {error}");
            return ExitStatus::Failed.code();
        }
    };
    let outcome = runtime.block_on(async {
        match cli.command {
            Command::Account(args) => run_account(args).await,
            Command::MigrateControlDb(args) => crate::migrate_control_db::run(args)
                .await
                .map_err(OperatorCliError::Migration),
        }
    });
    match outcome {
        Ok(()) => ExitStatus::Success.code(),
        Err(error) => {
            error.report();
            error.exit_status().code()
        }
    }
}

async fn run_account(args: AccountArgs) -> Result<(), OperatorCliError> {
    match args.action {
        AccountAction::Retire {
            jid,
            sqlite_database,
            session_wait,
        } => retire(&jid, &sqlite_database, Duration::from_secs(session_wait)).await,
    }
}

async fn retire(jid: &BareJid, path: &Path, wait: Duration) -> Result<(), OperatorCliError> {
    if !path.is_file() {
        return Err(OperatorCliError::Configuration(format!(
            "{} is not a database file",
            path.display()
        )));
    }
    let database = Database::from_config(
        "account retirement",
        &DatabaseConfig::new(
            DatabaseDriver::Sqlite,
            format!("sqlite://{}", path.to_string_lossy()),
        ),
    )
    .await
    .map_err(OperatorCliError::Connect)?;
    let retirement = retire_account(&database, jid)
        .await
        .map_err(OperatorCliError::Retirement)?;
    // From here on the retirement stands: what follows is printed with it,
    // whatever the outcome.
    let sessions = end_sessions(&database, jid, wait).await;
    let spellings = sweep_offline_spellings(&database, jid).await;
    println!(
        "{}",
        json!({
            "jid": retirement.jid,
            "newly_retired": retirement.newly_retired,
            "native_accounts_removed": retirement.native_accounts,
            "accounts_removed": retirement.accounts,
            "offline_messages_removed": retirement.offline_messages,
            "offline_spellings_removed": spellings.as_ref().ok(),
            "sessions": sessions_json(sessions.as_ref().ok()),
        })
    );
    if retirement.newly_retired {
        eprintln!("retired the JID; it is never issued again");
    } else {
        eprintln!("the JID was already retired");
    }
    spellings.map_err(OperatorCliError::OfflineSweep)?;
    let report = sessions.map_err(OperatorCliError::SessionEnding)?;
    let pending = report
        .replicas
        .iter()
        .filter(|replica| replica.ending == ReplicaEnding::Pending)
        .count();
    if pending > 0 {
        return Err(OperatorCliError::SessionsUnconfirmed { pending });
    }
    if report.replicas.is_empty() {
        eprintln!(
            "no server holds a lease: a server that serves within a day ends what is left of \
             the account's sessions"
        );
    } else if report
        .replicas
        .iter()
        .any(|replica| replica.ending == ReplicaEnding::Lapsed)
    {
        eprintln!(
            "every serving server ended the account's sessions; a server that stopped renewing \
             its lease ends what it holds if it serves again within a day"
        );
    } else {
        eprintln!("every serving server ended the account's sessions");
    }
    Ok(())
}

/// Ask every serving server to end the open sessions of the retired account
/// `jid` and wait for them for at most `wait`. Old leases, requests and
/// acknowledgements are removed first; a failure to remove them is reported
/// and changes nothing else.
async fn end_sessions(
    database: &Database,
    jid: &BareJid,
    wait: Duration,
) -> Result<SessionEndingReport, SessionEndingError> {
    if let Err(error) = prune_session_endings(database).await {
        eprintln!("warning: old session-ending rows were not removed: {error}");
    }
    let request = request_session_ending(database, jid).await?;
    await_session_endings(database, &request, wait).await
}

/// The `sessions` member of the printed object: one entry per server whose
/// lease counted, and whether no serving server is left to confirm.
fn sessions_json(report: Option<&SessionEndingReport>) -> Value {
    let Some(report) = report else {
        return json!({
            "request": Value::Null,
            "confirmed": false,
            "replicas": [],
        });
    };
    let replicas: Vec<Value> = report
        .replicas
        .iter()
        .map(|replica| {
            let ended = match replica.ending {
                ReplicaEnding::Completed(ended) => Some(ended),
                ReplicaEnding::Lapsed | ReplicaEnding::Pending => None,
            };
            json!({
                "replica": replica.replica.simple().to_string(),
                "node": replica.node,
                "state": replica.ending.label(),
                "streams_closed": ended.map(|ended| ended.streams_closed),
                "detached_sessions_ended": ended.map(|ended| ended.detached_sessions_ended),
            })
        })
        .collect();
    json!({
        "request": report.request.simple().to_string(),
        "confirmed": report.confirmed(),
        "replicas": replicas,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn exit_codes_are_stable() {
        assert_eq!(ExitStatus::Success.code(), 0);
        assert_eq!(ExitStatus::Failed.code(), 1);
        assert_eq!(ExitStatus::Usage.code(), 2);
        assert_eq!(ExitStatus::Pending.code(), 3);
    }
}
