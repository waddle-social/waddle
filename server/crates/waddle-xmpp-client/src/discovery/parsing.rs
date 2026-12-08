//! Validation of service discovery, upload, roster, and search IQ payloads.

use jid::BareJid;
use minidom::Element;

#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
use super::types::SpaceImages;
use super::types::{
    DiscoDataField, DiscoDataForm, DiscoIdentity, DiscoInfoResult, DiscoItem, DiscoveredChannel,
    DiscoveredChannelType, DiscoveredSpace, RoomBot, SpaceNode, UploadSlot,
};
use super::{
    BOOKMARKS_NS, DATA_FORMS_NS, DISCO_INFO_NS, DISCO_ITEMS_NS, PUBSUB_METADATA_FORM_TYPE,
    PUBSUB_NS, SPACES_NS, UPLOAD_NS,
};

// ── Parse helpers ─────────────────────────────────────────────────────────────

/// Parse a disco#info result IQ into a [`DiscoInfoResult`].
#[must_use]
pub fn parse_disco_info_result(iq: &Element, queried_jid: &str) -> Option<DiscoInfoResult> {
    let query = iq.get_child("query", DISCO_INFO_NS)?;
    let node = query.attr("node").map(str::to_string);

    let identities = query
        .children()
        .filter(|c| c.name() == "identity" && c.ns() == DISCO_INFO_NS)
        .map(|c| DiscoIdentity {
            category: c.attr("category").unwrap_or("").to_string(),
            identity_type: c.attr("type").unwrap_or("").to_string(),
            name: c.attr("name").map(str::to_string),
        })
        .collect();

    let features = query
        .children()
        .filter(|c| c.name() == "feature" && c.ns() == DISCO_INFO_NS)
        .filter_map(|c| c.attr("var").map(str::to_string))
        .collect();
    let forms = query
        .children()
        .filter(|c| c.name() == "x" && c.ns() == DATA_FORMS_NS)
        .filter_map(parse_disco_data_form)
        .collect();

    Some(DiscoInfoResult {
        jid: queried_jid.to_string(),
        node,
        identities,
        features,
        forms,
    })
}

fn parse_disco_data_form(form: &Element) -> Option<DiscoDataForm> {
    // XEP-0068 §4.3 (Incorrectly Specified FORM_TYPE): "If the FORM_TYPE
    // field is not hidden in a form with type='form' or type='result',
    // it MUST be ignored as a context indicator." Two conditions —
    // BOTH required:
    //
    //   1. The wrapping `<x/>` element MUST be `type='form'` or
    //      `type='result'`. A `submit` form is a user-supplied payload,
    //      not a context-bearing advertisement; a `cancel` form
    //      carries no fields by definition; an absent `type=` is
    //      malformed per XEP-0004 §3.1.
    //
    //   2. The FORM_TYPE field itself MUST carry `type='hidden'`.
    //
    // Downstream callers (e.g. push_vapid::parse_push_vapid_from_disco_info)
    // pick the form they trust by `form_type` match — so leaking a
    // FORM_TYPE from a `submit`/`cancel`/unknown form would let a
    // malicious or misconfigured server smuggle an attacker-claimed
    // context indicator into the typed result.
    let form_kind = form.attr("type");
    let form_type = if matches!(form_kind, Some("form") | Some("result")) {
        form.children()
            .filter(|child| child.name() == "field" && child.ns() == DATA_FORMS_NS)
            .find(|field| {
                field.attr("var") == Some("FORM_TYPE") && field.attr("type") == Some("hidden")
            })
            .and_then(|field| {
                field
                    .children()
                    .find(|child| child.name() == "value" && child.ns() == DATA_FORMS_NS)
                    .map(Element::text)
            })
    } else {
        None
    };
    let fields: Vec<DiscoDataField> = form
        .children()
        .filter(|child| child.name() == "field" && child.ns() == DATA_FORMS_NS)
        .filter_map(|field| {
            let var = field.attr("var")?.to_string();
            let values = field
                .children()
                .filter(|child| child.name() == "value" && child.ns() == DATA_FORMS_NS)
                .map(Element::text)
                .collect();
            Some(DiscoDataField { var, values })
        })
        .collect();
    if fields.is_empty() {
        return None;
    }
    Some(DiscoDataForm { form_type, fields })
}

/// Parse a disco#items result IQ into a list of [`DiscoItem`]s.
#[must_use]
pub fn parse_disco_items_result(iq: &Element) -> Option<Vec<DiscoItem>> {
    let query = iq.get_child("query", DISCO_ITEMS_NS)?;

    let items = query
        .children()
        .filter(|c| c.name() == "item" && c.ns() == DISCO_ITEMS_NS)
        .filter_map(|c| {
            let jid = c.attr("jid")?.to_string();
            Some(DiscoItem {
                jid,
                name: c.attr("name").map(str::to_string),
                node: c.attr("node").map(str::to_string),
            })
        })
        .collect();

    Some(items)
}

/// The bots a room lists on its bots node. An item that is not a bare JID
/// (or names a node) is not a bot and is skipped.
#[must_use]
pub fn room_bots_from_disco_items(items: Vec<DiscoItem>) -> Vec<RoomBot> {
    items
        .into_iter()
        .filter(|item| item.node.is_none())
        .filter_map(|item| {
            Some(RoomBot {
                jid: item.jid.parse().ok()?,
                name: item.name,
            })
        })
        .collect()
}

/// Build a space only when the service, node, and discovery metadata consistently identify a Waddle space.
#[must_use]
pub fn space_from_disco_item(
    spaces_jid: &BareJid,
    item: DiscoItem,
    info: &DiscoInfoResult,
) -> Option<DiscoveredSpace> {
    if item.jid != spaces_jid.to_string() {
        return None;
    }
    let id = SpaceNode::try_new(item.node?)?;
    if info.node.as_deref() != Some(id.as_str()) {
        return None;
    }
    if !info.has_form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#type", SPACES_NS) {
        return None;
    }
    let name = info
        .form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#title")
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .or(item.name)
        .unwrap_or_else(|| id.as_str().to_string());
    let description = info
        .form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#description")
        .filter(|description| !description.trim().is_empty())
        .map(str::to_string);
    Some(DiscoveredSpace {
        id,
        service_jid: spaces_jid.clone(),
        name,
        description,
        avatar_url: None,
        banner_url: None,
    })
}

#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
const AVATAR_METADATA_NS: &str = "urn:xmpp:avatar:metadata";
#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
const SPACE_AVATAR_ITEM: &str = "urn:xmpp:spaces:avatar:metadata:0";
#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
const SPACE_BANNER_ITEM: &str = "urn:xmpp:spaces:banner:metadata:0";

/// Whether `url` is an `https:` URL on `home_domain` or one of its subdomains.
///
/// A Space's owner publishes its image items, so a URL on another host would
/// make every member's client contact a host the server does not vouch for
/// (ADR-0020 D4).
#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
#[must_use]
pub fn is_first_party_image_url(url: &str, home_domain: &str) -> bool {
    let home = home_domain
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if home.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == home || host.ends_with(&format!(".{home}"))
}

/// The domain whose URLs a Space's images may use, for a Spaces service: the
/// server's own domain, which is the service's domain without its `spaces.`
/// label (`spaces.example.org` serves `example.org`). A service named any
/// other way vouches for its own domain and subdomains.
#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
#[must_use]
pub fn space_images_domain(service: &jid::BareJid) -> String {
    let domain = service.domain().to_string().to_ascii_lowercase();
    domain
        .strip_prefix("spaces.")
        .map_or_else(|| domain.clone(), str::to_string)
}

/// Read a space's avatar and banner out of its pubsub `<items/>` response.
#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
#[must_use]
pub fn parse_space_images(iq: &Element, space_id: &SpaceNode, home_domain: &str) -> SpaceImages {
    let mut images = SpaceImages::default();
    let Some(items) = iq
        .get_child("pubsub", PUBSUB_NS)
        .and_then(|pubsub| pubsub.get_child("items", PUBSUB_NS))
    else {
        return images;
    };
    if items.attr("node") != Some(space_id.as_str()) {
        return images;
    }
    for item in items
        .children()
        .filter(|child| child.name() == "item" && child.ns() == PUBSUB_NS)
    {
        let id = item.attr("id");
        if id != Some(SPACE_AVATAR_ITEM) && id != Some(SPACE_BANNER_ITEM) {
            continue;
        }
        let url = item
            .children()
            .filter(|child| child.name() == "metadata" && child.ns() == AVATAR_METADATA_NS)
            .flat_map(Element::children)
            .filter(|info| info.name() == "info" && info.ns() == AVATAR_METADATA_NS)
            .filter(|info| info.attr("type").is_some_and(|t| t.starts_with("image/")))
            .filter_map(|info| info.attr("url"))
            .find(|url| is_first_party_image_url(url, home_domain))
            .map(str::to_string);
        if id == Some(SPACE_AVATAR_ITEM) {
            images.avatar_url = url;
        } else {
            images.banner_url = url;
        }
    }
    images
}

/// Read channel bookmarks and their metadata from the selected space response.
#[must_use]
pub fn parse_space_channels_result(
    iq: &Element,
    space_id: &SpaceNode,
) -> Option<Vec<DiscoveredChannel>> {
    let pubsub = iq.get_child("pubsub", PUBSUB_NS)?;
    let items = pubsub.get_child("items", PUBSUB_NS)?;
    if items.attr("node") != Some(space_id.as_str()) {
        return None;
    }

    let channels = items
        .children()
        .filter(|child| child.name() == "item" && child.ns() == PUBSUB_NS)
        .filter_map(|item| {
            let room_jid: BareJid = item.attr("id")?.parse().ok()?;
            let conference = item.get_child("conference", BOOKMARKS_NS)?;
            let id = format!("{}::{}", space_id.as_str(), room_jid);
            let name = conference
                .attr("name")
                .filter(|name| !name.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    room_jid
                        .node()
                        .map(|node| node.as_str().to_string())
                        .unwrap_or_else(|| id.clone())
                });
            // XEP-0402 §2.2: an absent autojoin attr means `false`
            // (web parity — `bookmark.autojoin ?? false`). The user's
            // own PEP bookmark can still override this later in
            // `discover_topology`.
            let autojoin = matches!(conference.attr("autojoin"), Some("true") | Some("1"));
            Some((id, room_jid, name, autojoin))
        })
        .enumerate()
        .map(
            |(position, (id, room_jid, name, autojoin))| DiscoveredChannel {
                id,
                room_jid,
                name,
                description: None,
                channel_type: DiscoveredChannelType::Text,
                position: position as i32,
                space_id: space_id.clone(),
                autojoin,
                user_bookmark: None,
                bookmark_name: None,
                is_group_dm: false,
                members_only: None,
                pin_permission: None,
            },
        )
        .collect();

    Some(channels)
}

/// Parse an HTTP upload slot result IQ into an [`UploadSlot`].
#[must_use]
pub fn parse_upload_slot(iq: &Element) -> Option<UploadSlot> {
    let slot = iq.get_child("slot", UPLOAD_NS)?;
    let put_el = slot.get_child("put", UPLOAD_NS)?;
    let get_el = slot.get_child("get", UPLOAD_NS)?;

    let put_url = put_el.attr("url")?.to_string();
    let get_url = get_el.attr("url")?.to_string();

    let put_headers = put_el
        .children()
        .filter(|c| c.name() == "header" && c.ns() == UPLOAD_NS)
        .filter_map(|c| {
            let name = c.attr("name")?.to_string();
            let value = c.text();
            Some((name, value))
        })
        .collect();

    Some(UploadSlot {
        put_url,
        get_url,
        put_headers,
    })
}
