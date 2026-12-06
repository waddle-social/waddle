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
    let settings = TlsSettings::new(Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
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

/// The S2S local domains no active tenant of this process serves: a tenant
/// that failed to provision or attest, or was never loaded, is not serving its
/// domains (ADR-0020 D10). Such a domain is simply not reachable over S2S, as
/// the connection layer already answers it, and the other tenants' domains are
/// unaffected, so startup reports and carries on instead of failing.
pub fn unserved_local_domains(config: &S2sConfig, served: &ServedTenants) -> Vec<String> {
    config
        .local_domains()
        .iter()
        .filter(|domain| !served.serves(domain.as_domain_ref()))
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod post_quantum_tests {
    /// The provider Waddle installs must offer hybrid post-quantum key
    /// exchange first; `ring` has none, so a regression to it fails here.
    #[test]
    fn default_provider_prefers_hybrid_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let first = provider.kx_groups.first().expect("kx group").name();
        assert_eq!(first, rustls::NamedGroup::X25519MLKEM768);
    }
}
