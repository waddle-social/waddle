//! The account's own services and each room's call service, discovered
//! once per session through the shared resolver
//! (`waddle_xmpp_client::discovery`), never derived from the account
//! domain by the apps.

use std::collections::HashMap;

use jid::BareJid;
use waddle_xmpp_client::discovery::{
    discover_component_services_with, discover_room_call_service_with, DiscoveredComponentServices,
};

use crate::messaging_verbs::send_iq_with_timeout;
use crate::{WaddleClient, WaddleError};

/// Routing addresses and discovery evidence for the account's own domain.
/// `push`, `community` and `calls` are `None` when the deployment lists no
/// such service and use conventional addresses when discovery could not say.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleAccountServices {
    /// XEP-0045 MUC routing address, with the conventional fallback.
    pub muc: String,
    /// XEP-0503 Spaces routing address, with the conventional fallback.
    pub spaces: String,
    /// XEP-0357 App Server that registers push devices.
    pub push: Option<String>,
    /// Community pubsub service hosting the XEP-0472 feed and events.
    pub community: Option<String>,
    /// XEP-0272 group-call mixer for rooms on the account's MUC service.
    pub calls: Option<String>,
    /// Listed MUC service confirmed by `disco#info`, if known.
    #[uniffi(default = None)]
    pub discovered_muc: Option<String>,
    /// Listed Spaces service confirmed by `disco#info`, if known.
    #[uniffi(default = None)]
    pub discovered_spaces: Option<String>,
    /// Bare JIDs from the account domain's `disco#items`, unique and in listing order.
    #[uniffi(default = [])]
    pub components: Vec<String>,
}

impl From<&DiscoveredComponentServices> for WaddleAccountServices {
    fn from(services: &DiscoveredComponentServices) -> Self {
        Self {
            muc: services.muc.to_string(),
            spaces: services.spaces.to_string(),
            push: services.push.as_ref().map(ToString::to_string),
            community: services.community.as_ref().map(ToString::to_string),
            calls: services.calls.as_ref().map(ToString::to_string),
            discovered_muc: services.home_services.muc.as_ref().map(ToString::to_string),
            discovered_spaces: services
                .home_services
                .spaces
                .as_ref()
                .map(ToString::to_string),
            components: services
                .home_services
                .components
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

/// Discovery results for the current session. `generation` advances on
/// every connect and disconnect, so a walk that started in an earlier
/// session never stores its answer in this one.
#[derive(Default)]
pub(crate) struct ServiceCache {
    generation: u64,
    account: Option<DiscoveredComponentServices>,
    room_calls: HashMap<BareJid, Option<BareJid>>,
}

impl ServiceCache {
    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.account = None;
        self.room_calls.clear();
    }
}

impl WaddleClient {
    fn account_domain(&self) -> Result<String, WaddleError> {
        let bare = self.config.jid.split('/').next().unwrap_or_default();
        let jid: BareJid = bare.parse().map_err(|_| WaddleError::InvalidJid)?;
        Ok(jid.domain().to_string())
    }

    pub(crate) async fn discovered_account_services(
        &self,
    ) -> Result<DiscoveredComponentServices, WaddleError> {
        let generation = {
            let cache = self.services.lock().await;
            if let Some(account) = cache.account.as_ref() {
                return Ok(account.clone());
            }
            cache.generation
        };
        let domain = self.account_domain()?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let services =
            discover_component_services_with(&domain, |iq| send_iq_with_timeout(&handle, iq))
                .await
                .map_err(|_| WaddleError::InvalidJid)?;
        let mut cache = self.services.lock().await;
        if cache.generation == generation {
            cache.account = Some(services.clone());
        }
        Ok(services)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// Routing addresses and confirmed services and components for the
    /// account's own domain, discovered once per session.
    pub async fn account_services(&self) -> Result<WaddleAccountServices, WaddleError> {
        self.discovered_account_services()
            .await
            .map(|services| WaddleAccountServices::from(&services))
    }

    /// The group-call mixer for `room_jid`, or `None` when the room's own
    /// deployment advertises none (hide or disable the call UI then).
    /// A room on the account's MUC service uses the account's mixer; a
    /// room on another server uses the `conference/audio-video` Muji
    /// mixer listed by the domain that lists the room's MUC service.
    /// Cached per room service for the session.
    pub async fn room_call_service(&self, room_jid: String) -> Result<Option<String>, WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        let service = BareJid::from_parts(None, room.domain());
        let account = self.discovered_account_services().await?;
        let generation = {
            let cache = self.services.lock().await;
            if let Some(mixer) = cache.room_calls.get(&service) {
                return Ok(mixer.as_ref().map(ToString::to_string));
            }
            cache.generation
        };
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let mixer = discover_room_call_service_with(&room, &account, |iq| {
            send_iq_with_timeout(&handle, iq)
        })
        .await;
        let mut cache = self.services.lock().await;
        if cache.generation == generation {
            cache.room_calls.insert(service, mixer.clone());
        }
        Ok(mixer.map(|mixer| mixer.to_string()))
    }
}
