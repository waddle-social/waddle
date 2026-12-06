use anyhow::{Context, Result};
use tracing::info;
use waddle_ecdysis::InheritedListeners;
use waddle_server::config;
use waddle_server::config::ServerConfig;
use waddle_server::{server, telemetry};

/// glibc malloc serializes cross-thread frees on arena locks. Stanzas are
/// parsed on one Tokio worker and dropped on whichever worker the task has
/// been stolen to, so the default allocator contends under load. mimalloc
/// uses per-thread heaps with lock-free cross-thread frees. (jemalloc's
/// configure step fails in the Nix sandbox, so mimalloc is used instead.)
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
    // Install the aws-lc-rs crypto provider for rustls: it carries the hybrid
    // X25519MLKEM768 post-quantum key exchange, which ring lacks.
    rustls::crypto::aws_lc_rs::default_provider()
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

    // Storage is per-tenant Turso only (ADR-0022): `WADDLE_STORAGE` must say
    // so, and the default tenant's database is opened and attested before
    // the server state exists.
    let storage_config = config::StorageConfig::from_env()
        .map_err(|error| anyhow::anyhow!("Failed to load storage configuration: {error}"))?;
    let lineage_config = config::LineageConfig::from_env()
        .map_err(|e| anyhow::anyhow!("Failed to load database lineage configuration: {}", e))?;
    let default_tenant = server_config
        .tenancy
        .resolved_default_tenant_id(&xmpp_config.domain)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let storage = server::tenant_storage::TenantStorage::open(
        &storage_config,
        &default_tenant,
        &lineage_config,
    )
    .await?;
    info!("Tenant storage initialized");

    // Start the server
    let metrics_flush = server::start_with_config(
        storage,
        xmpp_config,
        server_config,
        lineage_config,
        inherited,
    )
    .await?;

    telemetry::shutdown(metrics_flush);

    Ok(())
}
