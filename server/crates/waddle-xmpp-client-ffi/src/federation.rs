//! `urn:waddle:s2s:0`: whether the account's server lets it into rooms
//! hosted on other servers.

use waddle_xmpp_client::discovery::{DiscoInfoResult, DiscoveryExt, WADDLE_S2S_FEATURE_NS};
use waddle_xmpp_client::ClientResult;

use crate::boundary_convert::jid_domain;
use crate::WaddleClient;

/// Whether an account-domain disco#info answer lists `urn:waddle:s2s:0`.
/// A failed lookup says nothing, so it reads as "not offered".
pub(crate) fn reaches_remote_rooms(info: &ClientResult<DiscoInfoResult>) -> bool {
    info.as_ref()
        .is_ok_and(|info| info.has_feature(WADDLE_S2S_FEATURE_NS))
}

/// The display name in a `server/im` disco#info identity, trimmed. Any
/// other identity, an empty name, or a failed lookup reads as "no name".
pub(crate) fn server_identity_name(info: &ClientResult<DiscoInfoResult>) -> Option<String> {
    let info = info.as_ref().ok()?;
    info.identities
        .iter()
        .filter(|identity| identity.category == "server" && identity.identity_type == "im")
        .filter_map(|identity| identity.name.as_deref())
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(str::to_owned)
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// The name a server gives itself: the `server/im` identity name on
    /// `domain`'s disco#info (XEP-0030). `None` when not connected, the
    /// lookup fails, or the server names no identity, so a host shows the
    /// bare domain instead.
    pub async fn server_display_name(&self, domain: String) -> Option<String> {
        let handle = self.clone_handle().await?;
        let info = handle.discover_info(&domain, None).await;
        server_identity_name(&info)
    }

    /// Whether the account's own domain advertises `urn:waddle:s2s:0` on
    /// disco#info: this account can join rooms on at least one other
    /// server. `false` when not connected or when the lookup fails, so a
    /// host offers remote rooms only on the server's word and asks again
    /// on a later session.
    pub async fn supports_remote_rooms(&self) -> bool {
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        let domain = jid_domain(&self.config.jid);
        let info = handle.discover_info(domain, None).await;
        if let Err(e) = &info {
            self.emit_error(format!("supports_remote_rooms failed: {e}"));
        }
        reaches_remote_rooms(&info)
    }
}
