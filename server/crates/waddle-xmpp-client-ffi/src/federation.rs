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

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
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
