use anyhow::{Context, Result};
use tracing::info;
use waddle_ecdysis::InheritedListeners;
use waddle_server::config;
use waddle_server::config::ServerConfig;
use waddle_server::{db, server, telemetry};

/// Tokio's default 2 MiB worker stack is no longer enough for the deepest
/// protocol futures (a debug/ci-test-profile session-initiate rewrite
/// overflows it and aborts the whole process — every connected socket then
/// resets without a close handshake; first tripped on CI by the #1702
/// merge). 8 MiB matches the platform main-thread default and keeps
/// headroom; the real long-term fix is boxing the fattest handler futures.
fn main() -> Result<()> {
    // Any argument selects an operator subcommand, which runs to completion
    // on its own runtime and exits. It is dispatched before listener
    // adoption: a subcommand owns no sockets and reads no serving
    // configuration. Without arguments the server starts.
    if std::env::args_os().len() > 1 {
        std::process::exit(waddle_server::operator_cli::run_from_args());
    }
    // SAFETY: This is the first startup operation, before runtime/telemetry
    // threads or other descriptor owners exist. The launcher exclusively
    // transfers the LISTEN_FDS descriptors at exec; this call adopts them once.
    let inherited = unsafe { InheritedListeners::from_env() };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .context("build tokio runtime")?
        .block_on(async_main(inherited))
}

async fn async_main(inherited: Option<InheritedListeners>) -> Result<()> {
    let inherited = inherited.map(InheritedListeners::into_listener_set);
    // Install the ring crypto provider for rustls (required for XMPP TLS)
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    // Initialize telemetry
    if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok() {
        telemetry::init().map_err(|e| anyhow::anyhow!("Failed to init telemetry: {}", e))?;
    } else {
        telemetry::init_local()
            .map_err(|e| anyhow::anyhow!("Failed to init local telemetry: {}", e))?;
    }

    info!("Waddle Server starting...");
    info!("Version: {}", env!("CARGO_PKG_VERSION"));
    info!("License: {}", env!("CARGO_PKG_LICENSE"));

    // Report inherited listeners captured from the launcher before runtime startup.
    if inherited.is_some() {
        info!("Inherited listeners from launcher");
    }

    // Load configuration
    let server_config = ServerConfig::from_env()
        .map_err(|e| anyhow::anyhow!("Failed to load server configuration: {}", e))?;
    server_config.log_config();
    let xmpp_config = server::XmppConfig::from_env()
        .map_err(|error| anyhow::anyhow!("Failed to load XMPP configuration: {error}"))?;

    // What migrations do with a database the retired migration history
    // built (stamp it, or refuse it) is chosen once, before the database is
    // opened, so every ledger reader in the process agrees.
    db::select_schema_baseline_from_env().map_err(|error| anyhow::anyhow!(error))?;

    // Initialize database (driver + DSN contract)
    let db_runtime = config::DatabaseRuntimeConfig::from_env()
        .map_err(|e| anyhow::anyhow!("Failed to load database runtime config: {}", e))?;
    let lineage_config = config::LineageConfig::from_env()
        .map_err(|e| anyhow::anyhow!("Failed to load database lineage configuration: {}", e))?;
    info!(
        driver = ?db_runtime.driver,
        "Using configured database runtime"
    );
    let mut db_config = db::DatabaseConfig::new(db_runtime.driver, db_runtime.database_url);
    db_config.pool_size = db_runtime.pool_size;
    db_config.acquire_timeout = db_runtime.acquire_timeout;
    if let Some(ref turso_cfg) = db_runtime.turso {
        tokio::fs::create_dir_all(&turso_cfg.data_dir)
            .await
            .with_context(|| {
                format!(
                    "failed to create Turso data directory {}",
                    turso_cfg.data_dir.display()
                )
            })?;
    }
    let db_pool = db::DatabasePool::try_new(db_config, db::PoolConfig).await?;
    let global_adopt_matched =
        db::bootstrap::bootstrap_global_owner(db_pool.global(), &lineage_config).await?;
    info!("Database initialized and migrations complete");

    // Start the server
    let metrics_flush = server::start_with_config(
        db_pool,
        xmpp_config,
        server_config,
        lineage_config,
        global_adopt_matched,
        inherited,
    )
    .await?;

    telemetry::shutdown(metrics_flush);

    Ok(())
}
