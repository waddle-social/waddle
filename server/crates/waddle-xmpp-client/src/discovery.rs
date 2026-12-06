//! Service discovery (XEP-0030), HTTP upload (XEP-0363), inbox (XEP-0430),
//! push notifications, and XEP-0503 Spaces topology discovery.

#[cfg(any(all(feature = "native", not(target_arch = "wasm32")), test))]
mod bookmarks;
pub(crate) mod ids;
mod iq;
mod parsing;
mod push_vapid;
mod services;
mod types;

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod ext;

pub use push_vapid::{
    parse_push_vapid_from_disco_info, parse_push_vapid_reply, PushVapidAdvertisement,
    PushVapidDiscoParseError, PushVapidReplyError, PUSH_VAPID_FIELD_KID,
    PUSH_VAPID_FIELD_PUBLIC_KEY, PUSH_VAPID_FORM_TYPE,
};

pub use iq::{
    build_disco_info_iq, build_disco_items_iq, build_muc_admin_affiliation_list_iq,
    build_muc_admin_affiliation_set_iq, build_muc_admin_role_set_iq, build_pubsub_items_iq,
    build_roster_get_iq, build_upload_slot_iq, build_user_search_form_iq, build_user_search_iq,
    build_waddle_inbox_mark_read_iq, parse_muc_admin_affiliation_query, parse_roster_result,
    parse_user_search_form, parse_user_search_result,
};
pub use parsing::{
    parse_disco_info_result, parse_disco_items_result, parse_space_channels_result,
    parse_upload_slot, room_bots_from_disco_items, space_from_disco_item,
};
#[cfg(any(feature = "native", feature = "wasm"))]
pub use services::{discover_component_services_with, discover_room_call_service_with};
pub use services::{
    is_call_service, is_community_service, is_muc_service, is_push_service, lists_room_service,
    resolve_component_services, resolve_room_call_service, room_service_host, ListedService,
    MUJI_NS, SOCIAL_FEED_NS,
};
pub use types::{
    DiscoDataField, DiscoDataForm, DiscoFeature, DiscoIdentity, DiscoInfoResult, DiscoItem,
    DiscoveredChannel, DiscoveredChannelType, DiscoveredComponentServices, DiscoveredHomeServices,
    DiscoveredSpace, DiscoveredTopology, MucAdminAffiliationItem, RoomBot, RosterResult, SpaceNode,
    UploadSlot, UserBookmark, UserSearchForm, UserSearchItem, UserSearchQuery, UserSearchResult,
    WaddleInboxMarkRead,
};

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use ext::DiscoveryExt;

/// Protocol token `http://jabber.org/protocol/disco#info`.
pub const DISCO_INFO_NS: &str = "http://jabber.org/protocol/disco#info";
/// Protocol token `http://jabber.org/protocol/disco#items`.
pub const DISCO_ITEMS_NS: &str = "http://jabber.org/protocol/disco#items";
/// Protocol token `urn:xmpp:http:upload:0`.
pub const UPLOAD_NS: &str = "urn:xmpp:http:upload:0";
/// Waddle-private namespace retained for the legacy `<mark-read/>` IQ.
///
/// XEP-0430's conformant `urn:xmpp:inbox:1` surface lives in
/// `waddle_xmpp::xep::xep0430` — the server-side wire types live in
/// that crate. The native discovery client doesn't consume the stream
/// today; the WASM browser client does, via the inbox-streaming flow.
pub const WADDLE_INBOX_NS: &str = "urn:waddle:inbox:0";
/// Protocol token `urn:xmpp:push:0`.
pub const PUSH_NS: &str = "urn:xmpp:push:0";
/// Protocol token `jabber:client`.
pub const CLIENT_NS: &str = "jabber:client";
/// Protocol token `jabber:x:data`.
pub const DATA_FORMS_NS: &str = "jabber:x:data";
/// Protocol token `http://jabber.org/protocol/rsm`.
pub const RSM_NS: &str = "http://jabber.org/protocol/rsm";
/// Protocol token `http://jabber.org/protocol/pubsub`.
pub const PUBSUB_NS: &str = "http://jabber.org/protocol/pubsub";
/// Protocol token `http://jabber.org/protocol/pubsub#meta-data`.
pub const PUBSUB_METADATA_FORM_TYPE: &str = "http://jabber.org/protocol/pubsub#meta-data";
/// Protocol token `urn:xmpp:bookmarks:1`.
pub const BOOKMARKS_NS: &str = "urn:xmpp:bookmarks:1";
/// Protocol token `urn:xmpp:spaces:0`.
pub const SPACES_NS: &str = "urn:xmpp:spaces:0";
/// Protocol token `urn:waddle:room:0`.
pub const WADDLE_ROOM_METADATA_FORM_TYPE: &str = "urn:waddle:room:0";
/// Protocol token `urn:waddle:server-info:0`: the form type of the
/// authenticated server metadata of the home server's disco#info.
pub const WADDLE_SERVER_INFO_FORM_TYPE: &str = "urn:waddle:server-info:0";
/// Protocol token `waddle#administered_tenants`: the field of the server
/// info form listing the other co-hosted tenants the account administers.
pub const WADDLE_ADMINISTERED_TENANTS_FIELD: &str = "waddle#administered_tenants";
/// `http://jabber.org/protocol/muc` — the XEP-0045 feature
/// advertised by Multi-User Chat services. Used at service
/// discovery time to identify which component hosts MUC rooms.
pub const MUC_NS: &str = "http://jabber.org/protocol/muc";
/// `urn:waddle:group-dm:0` — the disco#info feature a Waddle group-DM
/// room advertises. Group DMs are XEP-0045 rooms that belong on the
/// DM surface, not the channel list; topology discovery stamps
/// [`DiscoveredChannel::is_group_dm`] from this feature.
pub const WADDLE_GROUP_DM_FEATURE_NS: &str = "urn:waddle:group-dm:0";
/// `urn:waddle:s2s:0` — the feature an account domain lists in its
/// disco#info when the account can reach rooms on at least one other
/// server (plain XEP-0045 over server-to-server federation).
pub const WADDLE_S2S_FEATURE_NS: &str = "urn:waddle:s2s:0";
/// Synthetic space id assigned to MUC rooms that are *not* bookmarked
/// into any XEP-0503 space. Lets the UI place every joinable room
/// under some space without requiring server-side bookmark
/// administration first. Keep stable: clients may store the id as
/// part of their last-selected-space state.
pub const STANDALONE_SPACE_ID: &str = "standalone";
/// Protocol token `jabber:iq:search`.
pub const USER_SEARCH_NS: &str = "jabber:iq:search";
/// Protocol token `http://jabber.org/protocol/muc#admin`.
pub const MUC_ADMIN_NS: &str = "http://jabber.org/protocol/muc#admin";
pub use waddle_xmpp_core::disco::NODE_WADDLE_ROOM_BOTS;
pub use waddle_xmpp_core::roster::ROSTER_NS;

#[cfg(test)]
mod tests;
