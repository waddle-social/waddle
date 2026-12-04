//! Operator subcommands of the `waddle-server` binary.
//!
//! - `migrate-control-db` copies a stopped deployment's `control.db` into one
//!   Turso file per tenant (ADR-0022).
//!
//! Account retirement is not a subcommand: Turso takes an exclusive lock on a
//! tenant's file, so a second process cannot open it while the server runs.
//! An owner retires accounts through the running server with the XEP-0133
//! "Delete User" command ([`crate::admin::delete_user`]).
//!
//! A subcommand adopts no listeners, binds no socket, starts no telemetry
//! exporter and reads no serving configuration. Results go to standard
//! output and diagnostics to standard error.

use std::error::Error;

use clap::{Parser, Subcommand};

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
}

impl ExitStatus {
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Failed => 1,
            Self::Usage => 2,
        }
    }
}

/// Why a subcommand did not complete.
#[derive(Debug, thiserror::Error)]
pub enum OperatorCliError {
    #[error("control.db was not migrated")]
    Migration(#[source] crate::migrate_control_db::MigrateError),
}

impl OperatorCliError {
    pub fn exit_status(&self) -> ExitStatus {
        match self {
            Self::Migration(crate::migrate_control_db::MigrateError::Usage(_)) => ExitStatus::Usage,
            Self::Migration(_) => ExitStatus::Failed,
        }
    }

    fn report(&self) {
        eprintln!("error: {self}");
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
    /// Copy a stopped deployment's control.db into one Turso file per tenant
    /// (ADR-0022)
    MigrateControlDb(crate::migrate_control_db::MigrateArgs),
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
    }
}
