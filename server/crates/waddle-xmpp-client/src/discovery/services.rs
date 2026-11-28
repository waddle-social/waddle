//! Which addresses serve an account, and which call service serves a room.
//!
//! An account's services (MUC, Spaces, Push, Community, the call mixer) are
//! the components its own domain lists in XEP-0030 `disco#items`, told apart
//! by what each says in `disco#info`. A room's call service belongs to the
//! deployment that hosts the room, which for a room on another server is
//! not the account's. Nothing here derives an address from the account's
//! domain except the conventional fallback, and that only when discovery
//! could not say.
//!
//! The classification and resolution are pure so the native and wasm
//! clients share them; the walks take the IQ round-trip as a closure so
//! both transports drive the same code.

use jid::BareJid;

use super::types::{DiscoInfoResult, DiscoveredComponentServices};
use super::{MUC_NS, SPACES_NS};

/// XEP-0272 Muji: the feature a group-call mixer advertises.
pub const MUJI_NS: &str = "urn:xmpp:jingle:muji:0";
/// XEP-0472 Pubsub Social Feed: the feature the community service
/// advertises for the feed and events nodes it hosts.
pub const SOCIAL_FEED_NS: &str = "urn:xmpp:pubsub-social-feed:1";

/// One `disco#items` entry with what its `disco#info` said: `None` when
/// that query failed or did not parse.
pub type ListedService = (BareJid, Option<DiscoInfoResult>);

fn has_identity(info: &DiscoInfoResult, category: &str, identity_type: &str) -> bool {
    info.identities
        .iter()
        .any(|identity| identity.category == category && identity.identity_type == identity_type)
}

/// A XEP-0045 MUC service: it lists the MUC feature. A
/// `conference/audio-video` mixer is never the MUC service.
#[must_use]
pub fn is_muc_service(info: &DiscoInfoResult) -> bool {
    info.has_feature(MUC_NS) && !has_identity(info, "conference", "audio-video")
}

/// A group-call mixer: the `conference/audio-video` identity with the
/// XEP-0272 Muji feature.
#[must_use]
pub fn is_call_service(info: &DiscoInfoResult) -> bool {
    has_identity(info, "conference", "audio-video") && info.has_feature(MUJI_NS)
}

/// A XEP-0357 App Server: the `pubsub/push` identity (§5).
#[must_use]
pub fn is_push_service(info: &DiscoInfoResult) -> bool {
    has_identity(info, "pubsub", "push")
}

/// The community pubsub service: it advertises the XEP-0472 feed.
#[must_use]
pub fn is_community_service(info: &DiscoInfoResult) -> bool {
    info.has_feature(SOCIAL_FEED_NS)
}

fn conventional(prefix: &str, domain: &str) -> Result<BareJid, jid::Error> {
    format!("{prefix}.{domain}").parse()
}

/// The listed service `matches` picks, or the conventional `<prefix>.<domain>`
/// when discovery could not say: no listing at all, or the conventional
/// address is listed but its `disco#info` failed. A listing that names no
/// such service means the deployment has none.
fn optional_service(
    listed: Option<&[ListedService]>,
    domain: &str,
    prefix: &str,
    matches: fn(&DiscoInfoResult) -> bool,
) -> Result<Option<BareJid>, jid::Error> {
    let fallback = conventional(prefix, domain)?;
    let Some(listed) = listed else {
        return Ok(Some(fallback));
    };
    if let Some((jid, _)) = listed
        .iter()
        .find(|(_, info)| info.as_ref().is_some_and(matches))
    {
        return Ok(Some(jid.clone()));
    }
    let fallback_unknown = listed
        .iter()
        .any(|(jid, info)| *jid == fallback && info.is_none());
    Ok(fallback_unknown.then_some(fallback))
}

/// Resolve an account's services from its domain's `disco#items` listing.
///
/// `listed` is `None` when the listing could not be read or was empty. MUC
/// and Spaces always resolve (to `muc.<domain>` / `spaces.<domain>` when no
/// listed component qualifies), since every Waddle deployment has them. Push,
/// Community and the call mixer resolve to `None` when the listing shows the
/// deployment has none; see [`optional_service`] for when the conventional
/// name stands in.
///
/// # Errors
///
/// Returns a JID error when `domain` cannot form a service address.
pub fn resolve_component_services(
    domain: &str,
    listed: Option<&[ListedService]>,
) -> Result<DiscoveredComponentServices, jid::Error> {
    let entries = listed.unwrap_or_default();
    let find = |matches: &dyn Fn(&DiscoInfoResult) -> bool| {
        entries
            .iter()
            .find(|(_, info)| info.as_ref().is_some_and(matches))
            .map(|(jid, _)| jid.clone())
    };
    let muc = match find(&is_muc_service)
        .or_else(|| find(&|info| has_identity(info, "conference", "text")))
    {
        Some(muc) => muc,
        None => conventional("muc", domain)?,
    };
    let spaces = match find(&|info| info.has_feature(SPACES_NS)) {
        Some(spaces) => spaces,
        None => conventional("spaces", domain)?,
    };
    Ok(DiscoveredComponentServices {
        muc,
        spaces,
        push: optional_service(listed, domain, "push", is_push_service)?,
        community: optional_service(listed, domain, "community", is_community_service)?,
        calls: optional_service(listed, domain, "calls", is_call_service)?,
    })
}

/// The domain expected to list a room's MUC service: the service's domain
/// without its first label (`muc.waddle.social` → `waddle.social`). `None`
/// for a single-label service domain.
#[must_use]
pub fn room_service_host(room: &BareJid) -> Option<String> {
    let (_, host) = room.domain().as_str().split_once('.')?;
    (!host.is_empty()).then(|| host.to_string())
}

/// Whether `listed` names the room's MUC service, which is what shows that
/// the listing domain hosts the room.
#[must_use]
pub fn lists_room_service(listed: &[BareJid], room: &BareJid) -> bool {
    listed
        .iter()
        .any(|jid| jid.node().is_none() && jid.domain() == room.domain())
}

/// The call mixer a room's host lists, or `None` when it lists none. There
/// is no fallback: an address the room's host did not advertise is never
/// used for its calls.
#[must_use]
pub fn resolve_room_call_service(listed: &[ListedService]) -> Option<BareJid> {
    listed
        .iter()
        .find(|(_, info)| info.as_ref().is_some_and(is_call_service))
        .map(|(jid, _)| jid.clone())
}

#[cfg(any(feature = "native", feature = "wasm"))]
mod walk {
    use std::future::Future;

    use futures::stream::{self, StreamExt};
    use jid::BareJid;
    use minidom::Element;

    use super::{
        lists_room_service, resolve_component_services, resolve_room_call_service,
        room_service_host, ListedService,
    };
    use crate::discovery::iq::{build_disco_info_iq, build_disco_items_iq};
    use crate::discovery::parsing::{parse_disco_info_result, parse_disco_items_result};
    use crate::discovery::types::DiscoveredComponentServices;

    const DISCO_CONCURRENCY: usize = 8;

    /// The service JIDs `domain` lists (items without a node), deduplicated
    /// in listing order. `None` when the listing failed or was empty.
    async fn list_services<S, F, E>(domain: &str, send: &S) -> Option<Vec<BareJid>>
    where
        S: Fn(Element) -> F,
        F: Future<Output = Result<Element, E>>,
    {
        let reply = send(build_disco_items_iq(domain, None)).await.ok()?;
        let mut services: Vec<BareJid> = Vec::new();
        for item in parse_disco_items_result(&reply)? {
            if item.node.is_some() {
                continue;
            }
            let Ok(jid) = item.jid.parse::<BareJid>() else {
                continue;
            };
            if !services.contains(&jid) {
                services.push(jid);
            }
        }
        (!services.is_empty()).then_some(services)
    }

    async fn with_info<S, F, E>(services: Vec<BareJid>, send: &S) -> Vec<ListedService>
    where
        S: Fn(Element) -> F,
        F: Future<Output = Result<Element, E>>,
    {
        stream::iter(services)
            .map(|jid| async move {
                let raw = jid.to_string();
                let info = send(build_disco_info_iq(&raw, None))
                    .await
                    .ok()
                    .and_then(|reply| parse_disco_info_result(&reply, &raw));
                (jid, info)
            })
            .buffered(DISCO_CONCURRENCY)
            .collect()
            .await
    }

    /// Walk `domain`'s `disco#items` and each item's `disco#info`, then
    /// resolve the account's services ([`resolve_component_services`]).
    /// `send` is one IQ round-trip; a failed query only narrows what
    /// discovery can say.
    ///
    /// # Errors
    ///
    /// Returns a JID error when `domain` cannot form a service address.
    pub async fn discover_component_services_with<S, F, E>(
        domain: &str,
        send: S,
    ) -> Result<DiscoveredComponentServices, jid::Error>
    where
        S: Fn(Element) -> F,
        F: Future<Output = Result<Element, E>>,
    {
        let listed = match list_services(domain, &send).await {
            Some(services) => Some(with_info(services, &send).await),
            None => None,
        };
        resolve_component_services(domain, listed.as_deref())
    }

    /// The call mixer serving `room`'s group calls. A room on the account's
    /// own MUC service uses the account's mixer. Any other room uses the
    /// mixer its own host lists, where the host is the domain whose
    /// `disco#items` lists the room's MUC service ([`room_service_host`]);
    /// `None` when no such host or mixer is found.
    pub async fn discover_room_call_service_with<S, F, E>(
        room: &BareJid,
        account: &DiscoveredComponentServices,
        send: S,
    ) -> Option<BareJid>
    where
        S: Fn(Element) -> F,
        F: Future<Output = Result<Element, E>>,
    {
        if room.domain() == account.muc.domain() {
            return account.calls.clone();
        }
        let host = room_service_host(room)?;
        let services = list_services(&host, &send).await?;
        if !lists_room_service(&services, room) {
            return None;
        }
        resolve_room_call_service(&with_info(services, &send).await)
    }
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub use walk::{discover_component_services_with, discover_room_call_service_with};
