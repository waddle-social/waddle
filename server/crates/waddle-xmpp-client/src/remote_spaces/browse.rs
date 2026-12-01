//! Browsing a whole server: the services its domain lists, the public Spaces
//! on its Spaces service, the rooms each Space lists, and the public rooms of
//! its MUC service that no Space holds.
//!
//! Everything is asked of the remote domain itself through the home server's
//! federation router (XEP-0030 on the domain, then on each service it lists;
//! a XEP-0060 read of each Space). The host decides what a remote asker may
//! see, so a room or Space it does not list is not offered here.

use std::future::Future;

use jid::{BareJid, DomainPart, DomainRef};

use crate::discovery::{
    build_disco_info_iq, build_disco_items_iq, is_muc_service, parse_disco_info_result,
    parse_disco_items_result, DiscoInfoResult, DiscoItem, SpaceNode, PUBSUB_METADATA_FORM_TYPE,
    PUBSUB_NS, SPACES_NS,
};
use crate::error::ClientResult;
use crate::push::CommandDriver;

use super::address::{parse_server_domain, room_is_hosted_by, SpaceAddress};
use super::error::RemoteSpaceError;
use super::space_read::{fetch_space_rooms, room_jid, MAX_LISTED};
use super::types::{
    FollowedRoom, RemoteRoom, RemoteSpace, RoomHosting, ServerListing, ServerServices,
};

/// Spaces read at the same time, so a server with many gets no burst.
const SPACE_READ_CONCURRENCY: usize = 4;

/// Services of a domain asked about themselves.
const MAX_SERVICES: usize = 32;

/// Pick the MUC and Spaces services from what a domain's items said about
/// themselves. A service advertising the Spaces namespace wins; then a
/// PubSub service named `spaces.…`; then any PubSub service.
#[must_use]
pub fn choose_services(
    domain: DomainPart,
    answers: &[(BareJid, DiscoInfoResult)],
) -> ServerServices {
    let muc = answers
        .iter()
        .find(|(_, info)| is_muc_service(info))
        .map(|(jid, _)| jid.clone());
    let rank = |(jid, info): &&(BareJid, DiscoInfoResult)| {
        if info.has_feature(SPACES_NS) {
            0
        } else if jid.domain().as_str().split('.').next() == Some("spaces") {
            1
        } else {
            2
        }
    };
    let spaces = answers
        .iter()
        .filter(|(_, info)| is_pubsub_service(info))
        .min_by_key(rank)
        .map(|(jid, _)| jid.clone());
    ServerServices {
        domain,
        muc,
        spaces,
    }
}

fn is_pubsub_service(info: &DiscoInfoResult) -> bool {
    info.has_feature(PUBSUB_NS)
        || info
            .identities
            .iter()
            .any(|identity| identity.category == "pubsub")
}

/// Everything a user can add from `domain`: its Spaces with their rooms, and
/// the MUC service's public rooms that no Space holds. A server without a
/// Spaces (or MUC) service lists none of that kind; one with neither returns
/// an empty listing.
///
/// # Errors
///
/// [`RemoteSpaceError::InvalidDomain`] when `domain` is not a domain, or the
/// client error when the server's own `disco#items` cannot be read. Failures
/// further down only narrow the listing.
pub async fn browse_server<D: CommandDriver>(
    driver: &D,
    domain: &str,
) -> Result<ServerListing, RemoteSpaceError> {
    let domain = parse_server_domain(domain)?;
    let services = discover_services(driver, domain).await?;
    let spaces = match &services.spaces {
        Some(service) => list_spaces(driver, &services.domain, service).await?,
        None => Vec::new(),
    };
    let loose_rooms = match &services.muc {
        Some(service) => {
            let in_space: Vec<&BareJid> = spaces
                .iter()
                .flat_map(|space| space.rooms.iter().flatten())
                .map(|room| &room.jid)
                .collect();
            list_muc_rooms(driver, &services.domain, service)
                .await?
                .into_iter()
                .filter(|room| !in_space.contains(&&room.jid))
                .collect()
        }
        None => Vec::new(),
    };
    Ok(ServerListing {
        services,
        spaces,
        loose_rooms,
    })
}

async fn discover_services<D: CommandDriver>(
    driver: &D,
    domain: DomainPart,
) -> ClientResult<ServerServices> {
    let items = driver
        .send_iq(build_disco_items_iq(domain.as_str(), None))
        .await?;
    let mut components: Vec<BareJid> = Vec::new();
    for item in parse_disco_items_result(&items).unwrap_or_default() {
        if item.node.is_some() {
            continue;
        }
        let Ok(jid) = item.jid.parse::<BareJid>() else {
            continue;
        };
        if jid.node().is_none() && !components.contains(&jid) {
            components.push(jid);
        }
    }
    components.truncate(MAX_SERVICES);
    let answers = map_limited(components, SPACE_READ_CONCURRENCY, |jid| async move {
        // A component that does not answer is not one of the two services.
        let reply = driver
            .send_iq(build_disco_info_iq(&jid.to_string(), None))
            .await
            .ok()?;
        let info = parse_disco_info_result(&reply, &jid.to_string())?;
        Some((jid, info))
    })
    .await
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    Ok(choose_services(domain, &answers))
}

/// The public Spaces on a Spaces service, as the host describes each.
async fn list_spaces<D: CommandDriver>(
    driver: &D,
    domain: &DomainRef,
    service: &BareJid,
) -> ClientResult<Vec<RemoteSpace>> {
    let items = driver
        .send_iq(build_disco_items_iq(&service.to_string(), None))
        .await?;
    let nodes: Vec<(SpaceNode, Option<String>)> = parse_disco_items_result(&items)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let name = item_name(&item);
            Some((SpaceNode::try_new(item.node?)?, name))
        })
        .take(MAX_LISTED)
        .collect();
    let spaces = map_limited(
        nodes,
        SPACE_READ_CONCURRENCY,
        |(node, item_name)| async move {
            let address = SpaceAddress {
                service: service.clone(),
                node,
            };
            describe_space(driver, domain, address, item_name).await
        },
    )
    .await;
    Ok(spaces.into_iter().flatten().collect())
}

async fn describe_space<D: CommandDriver>(
    driver: &D,
    domain: &DomainRef,
    address: SpaceAddress,
    item_name: Option<String>,
) -> Option<RemoteSpace> {
    let reply = driver
        .send_iq(build_disco_info_iq(
            &address.service.to_string(),
            Some(address.node.as_str()),
        ))
        .await
        .ok()?;
    let info = parse_disco_info_result(&reply, &address.service.to_string())?;
    // Nodes that are not Spaces are not offered. XEP-0503 recognises a Space
    // by `pubsub#type`; the `urn:xmpp:spaces:0` feature is not required.
    if !info.has_form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#type", SPACES_NS) {
        return None;
    }
    let field = |var: &str| {
        info.form_value(PUBSUB_METADATA_FORM_TYPE, var)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let rooms = fetch_space_rooms(driver, &address)
        .await
        .ok()
        .map(|rooms| rooms_of(domain, rooms));
    Some(RemoteSpace {
        title: field("pubsub#title").or(item_name),
        description: field("pubsub#description"),
        address,
        rooms,
    })
}

/// The rooms a MUC service lists (XEP-0045 §6.3).
async fn list_muc_rooms<D: CommandDriver>(
    driver: &D,
    domain: &DomainRef,
    service: &BareJid,
) -> ClientResult<Vec<RemoteRoom>> {
    let reply = driver
        .send_iq(build_disco_items_iq(&service.to_string(), None))
        .await?;
    let mut rooms: Vec<RemoteRoom> = Vec::new();
    for item in parse_disco_items_result(&reply).unwrap_or_default() {
        if item.node.is_some() || rooms.len() >= MAX_LISTED {
            continue;
        }
        let Some(jid) = room_jid(&item.jid) else {
            continue;
        };
        if rooms.iter().any(|room| room.jid == jid) {
            continue;
        }
        let name = item_name(&item);
        rooms.push(RemoteRoom {
            hosting: hosting(&jid, domain),
            jid,
            name,
        });
    }
    Ok(rooms)
}

fn item_name(item: &DiscoItem) -> Option<String> {
    item.name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn hosting(room: &BareJid, domain: &DomainRef) -> RoomHosting {
    if room_is_hosted_by(room, domain) {
        RoomHosting::Hosted
    } else {
        RoomHosting::OtherServer
    }
}

/// A Space's rooms, each flagged by whether `domain` hosts it.
pub(super) fn rooms_of(domain: &DomainRef, rooms: Vec<FollowedRoom>) -> Vec<RemoteRoom> {
    rooms
        .into_iter()
        .map(|room| RemoteRoom {
            hosting: hosting(&room.jid, domain),
            jid: room.jid,
            name: room.name,
        })
        .collect()
}

/// Run `run` over `items`, a few at a time, keeping their order.
#[cfg(any(feature = "native", feature = "wasm"))]
async fn map_limited<T, R, F, Fut>(items: Vec<T>, limit: usize, run: F) -> Vec<R>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = R>,
{
    use futures::stream::{self, StreamExt};

    stream::iter(items).map(run).buffered(limit).collect().await
}

#[cfg(not(any(feature = "native", feature = "wasm")))]
async fn map_limited<T, R, F, Fut>(items: Vec<T>, _limit: usize, mut run: F) -> Vec<R>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = R>,
{
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        results.push(run(item).await);
    }
    results
}
