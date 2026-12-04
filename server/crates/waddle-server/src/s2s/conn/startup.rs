//! Process startup of the S2S service: whether it runs, and the snapshot it
//! runs with.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::Arc;

use thiserror::Error;

use crate::s2s::config::{ConfigError, PeerScope, S2sActivation, S2sConfig};
use crate::s2s::route::ServedTenants;
use crate::s2s::verify::TlsSettings;

/// The inherited-listener name of the S2S socket.
pub const S2S_LISTENER_NAME: &str = "s2s";

/// Why S2S could not start. The process does not start either: an operator
/// who enabled S2S gets it or an error, never a silent fallback.
#[derive(Debug, Error)]
pub enum StartupError {
    #[error("S2S configuration: {0}")]
    Config(#[from] ConfigError),
    #[error("S2S local domain {index} is not a domain of any active tenant of this process")]
    UnservedLocalDomain { index: usize },
    #[error("the inherited `s2s` listener is not bound to the configured `listen` address")]
    InheritedListenerMismatch,
}

/// Load and validate the S2S snapshot when the environment enables S2S.
///
/// While S2S is off this returns `None` without reading any S2S file. Its
/// TLS configurations use the ring provider, pinned here rather than taken
/// from the process default, so the verifier's algorithm set and the TLS
/// stack's always agree. The snapshot's local domains are checked against
/// the tenants the process serves by [`check_local_domains`], once those are
/// known.
pub async fn load_enabled_config() -> Result<Option<Arc<S2sConfig>>, StartupError> {
    load_enabled_config_from(|name| std::env::var_os(name)).await
}

/// [`load_enabled_config`] with the activation variables read through
/// `variable` instead of the process environment.
pub async fn load_enabled_config_from(
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Arc<S2sConfig>>, StartupError> {
    let settings = TlsSettings::new(Arc::new(rustls::crypto::ring::default_provider()));
    load_config(S2sActivation::from_variables(variable)?, settings).await
}

/// Load and validate the snapshot `activation` names, checking certificates
/// and CRLs with `settings`. `None`, without reading any file, when S2S is
/// disabled.
pub async fn load_config(
    activation: S2sActivation,
    settings: TlsSettings,
) -> Result<Option<Arc<S2sConfig>>, StartupError> {
    let path = match activation {
        S2sActivation::Disabled => return Ok(None),
        S2sActivation::Enabled(path) => path,
    };
    Ok(Some(Arc::new(S2sConfig::load(&path, settings).await?)))
}

/// Check the `s2s` listener inherited through `LISTEN_FDS` against the
/// configured `listen` address under the default [`PeerScope::Test`]; see
/// [`check_inherited_listener_in`].
pub fn check_inherited_listener(
    configured: SocketAddr,
    actual: SocketAddr,
) -> Result<(), StartupError> {
    check_inherited_listener_in(configured, actual, PeerScope::Test)
}

/// Check the `s2s` listener inherited through `LISTEN_FDS` against the
/// configured `listen` address. A cold start binds `listen` itself, which
/// the loader has checked is loopback under [`PeerScope::Test`]; an
/// inherited descriptor was bound by the launcher and could be bound
/// anywhere, so it is accepted only on the address `listen` names, and
/// under [`PeerScope::Test`] only on a loopback address.
///
/// The port must equal the configured one, with one exception: when
/// `listen` names port zero, any port is accepted, because the first
/// process of that configuration bound an ephemeral port and its
/// successors inherit it. Only the native fixture configures port zero; a
/// nonzero `listen` port never matches another port, and the address must
/// match in either case.
pub fn check_inherited_listener_in(
    configured: SocketAddr,
    actual: SocketAddr,
    scope: PeerScope,
) -> Result<(), StartupError> {
    let port_matches = configured.port() == 0 || configured.port() == actual.port();
    let scope_allows = scope == PeerScope::Public || actual.ip().is_loopback();
    if scope_allows && actual.ip() == configured.ip() && port_matches {
        Ok(())
    } else {
        Err(StartupError::InheritedListenerMismatch)
    }
}

/// Every S2S local domain must be a domain some active tenant serves to
/// remote senders: its account domain or the domain of one of its services
/// (ADR-0020 D10). A tenant's domain the snapshot does not list is simply
/// not reachable over S2S; a local domain no tenant serves is refused, and
/// never read as the default tenant's.
pub fn check_local_domains(config: &S2sConfig, served: &ServedTenants) -> Result<(), StartupError> {
    match config
        .local_domains()
        .iter()
        .position(|domain| !served.serves(domain.as_domain_ref()))
    {
        Some(index) => Err(StartupError::UnservedLocalDomain { index }),
        None => Ok(()),
    }
}
