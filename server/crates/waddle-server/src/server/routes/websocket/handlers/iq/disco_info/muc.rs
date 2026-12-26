use super::{
    build_disco_info_response, build_disco_info_response_with_extensions, build_room_metadata_form,
    command_name_by_boundary, extension_features_for_disco, get_managed_channel_for_room,
    get_room_actor, internal_server_error_iq_error, is_muc_room_jid, item_not_found_iq_error,
    muc_room_features, muc_service_features, room_space_link, warn, Affiliation, BareJid,
    CommandBoundary, DiscoInfoRequest, DiscoInfoResponse, Element, Feature, GetSnapshot, Identity,
    RoomSpaceLink, WebSocketState, DATA_FORMS_NS, NODE_COMMANDS, NS_CHANNEL_SEARCH,
};

use super::super::event_planning_access::is_private_event_room;
use super::super::managed_channel_standing;
use super::super::room_commands::{
    offered_room_commands, room_command_eligibility, RoomCommandEligibility, RoomCommandError,
    RoomCommandStep,
};
use super::super::waiting_room_level;
use crate::server::xmpp_channels::XmppChannelRecord;
use waddle_xmpp::admin::{
    NS_CALL_ADMIT, NS_CALL_DENY, NS_CALL_REMOVE, NS_CALL_WAITING_ROOM, NS_GROUP_DM_RENAME,
};
use waddle_xmpp::muc::roominfo::MucRoomInfo;
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::xep::xep0503::build_meeting_room_metadata_form;

/// Whether the requester owns the room `room` by a standing that counts.
async fn owns_room(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'_>,
    room: &BareJid,
    snapshot: &waddle_xmpp::muc::MucRoom,
) -> bool {
    let Some(requester) = req.requester else {
        return false;
    };
    let account = requester.to_bare();
    let standing = crate::server::routes::websocket::room_standing::room_standing(
        state,
        room,
        &account,
        &crate::permissions::host_grant::PrincipalEvidence::NoStream,
        Some(snapshot.affiliation(&account)),
    )
    .await;
    standing.affiliation() == Some(Affiliation::Owner)
}

/// Private event titles require the current owner's membership decision.
async fn private_event_discovery_denial<'a>(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'a>,
    room: &BareJid,
    expected_generation: Option<uuid::Uuid>,
) -> Option<DiscoInfoResponse<'a>> {
    if !is_private_event_room(room) {
        return None;
    }
    let access = async {
        let (Some(requester), Some(expected_generation)) = (req.requester, expected_generation)
        else {
            return Ok(false);
        };
        let Some(actor) = get_room_actor(state, room).await else {
            return Ok(false);
        };
        let access =
            super::super::event_planning_access::local_event_planning_access(&actor, requester)
                .await?;
        let standing = crate::server::routes::websocket::room_standing::room_standing(
            state,
            room,
            &requester.to_bare(),
            &crate::permissions::host_grant::PrincipalEvidence::NoStream,
            Some(access.affiliation),
        )
        .await;
        Ok(standing
            .affiliation()
            .is_some_and(|affiliation| affiliation >= Affiliation::Member)
            && access.generation.0 == expected_generation)
    }
    .await;
    match access {
        Ok(true) => None,
        Ok(false) => Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            item_not_found_iq_error("Requested item not found."),
        )),
        Err(()) => Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            internal_server_error_iq_error("Internal server error."),
        )),
    }
}

/// An event's dedicated room (`urn:waddle:meeting:0`) is described to the
/// accounts a join would admit, whether or not the room is loaded: the
/// standing is read from the permission store, so a member sees that the
/// room is archived before entering it. To anyone else it does not exist.
async fn meeting_room_discovery_denial<'a>(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'a>,
    room: &BareJid,
    channel: &XmppChannelRecord,
) -> Option<DiscoInfoResponse<'a>> {
    let standing = match req.requester {
        Some(requester) => {
            managed_channel_standing(state, room, &requester.to_bare(), channel, true).await
        }
        None => Ok(None),
    };
    match standing {
        Ok(Some(affiliation)) if affiliation >= Affiliation::Member => None,
        Ok(_) => Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            item_not_found_iq_error("Requested item not found."),
        )),
        Err(()) => Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            internal_server_error_iq_error("Internal server error."),
        )),
    }
}

/// The Waddle room metadata form of a room of `channel_type`.
fn room_metadata_form(
    channel_type: &str,
    pin_permission: &str,
    waiting_room: Option<WaitingRoomLevel>,
    archived: bool,
) -> Element {
    if channel_type == waddle_xmpp::ChannelType::Meeting.as_str() {
        build_meeting_room_metadata_form(pin_permission, waiting_room, archived)
    } else {
        build_room_metadata_form(channel_type, pin_permission, waiting_room)
    }
}

/// XEP-0045 §7.12 well-known disco node for reserved-nick discovery.
const NODE_ROOMUSER_ITEM: &str = "x-roomuser-item";

/// XEP-0045 §18.1.1: the well-known disco node for the extensions a room
/// lets through.
pub(crate) const NODE_MUC_TRAFFIC: &str = "http://jabber.org/protocol/muc#traffic";

/// Snapshot-ask deadline for reserved-nick discovery: a wedged room
/// actor must not stall disco#info handling.
const RESERVED_NICK_ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// XEP-0030 routing classification for a disco#info target as seen by the
/// MUC dispatcher.
///
/// The MUC handler must only consult the `RoomRegistryActor` for targets that
/// are actually hosted on the MUC service domain. Any other target (a sibling
/// component such as `upload.<domain>`, or a JID on a non-MUC domain) is
/// `NotMuc` and the handler defers to the next handler **without** touching the
/// room registry — see #757, where a wedged `RoomRegistryActor` froze
/// disco#info for every component because the MUC handler looked rooms up
/// unconditionally.
#[derive(Debug, PartialEq)]
enum MucDiscoTarget {
    /// The MUC service JID itself (`muc.<domain>`).
    Service,
    /// A room hosted on the MUC service (`<node>@muc.<domain>`).
    Room(BareJid),
    /// Not a MUC target — the dispatcher returns `None`.
    NotMuc,
}

/// Decide how the MUC dispatcher should treat a disco#info target, without any
/// I/O. Pure so the routing decision is verifiable in isolation.
fn classify_muc_disco_target(target_to: Option<&str>, muc_domain: &str) -> MucDiscoTarget {
    if target_to == Some(muc_domain) {
        return MucDiscoTarget::Service;
    }
    let Some(target) = target_to else {
        return MucDiscoTarget::NotMuc;
    };
    let room_target = target.split('/').next().unwrap_or(target);
    let Ok(room_jid) = room_target.parse::<BareJid>() else {
        return MucDiscoTarget::NotMuc;
    };
    if room_jid.domain().as_str() != muc_domain {
        return MucDiscoTarget::NotMuc;
    }
    MucDiscoTarget::Room(room_jid)
}

fn group_dm_shared_name(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn advertise_call_admission(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'_>,
    features: &mut Vec<Feature>,
) {
    if state.serves_calls(req.domain)
        && req
            .request_iq
            .to()
            .is_some_and(|to| to.resource().is_none())
    {
        features.push(Feature::new(
            waddle_xmpp::xep::xep_waddle_call_admission::NS_CALL_ADMISSION,
        ));
    }
}

async fn advertise_room_commands(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'_>,
    room: &BareJid,
    group_dm: bool,
    features: &mut Vec<Feature>,
) {
    if req
        .request_iq
        .to()
        .is_some_and(|jid| jid.resource().is_none())
        && if group_dm {
            room_command_eligibility(
                state,
                room,
                req.requester,
                NS_GROUP_DM_RENAME,
                RoomCommandStep::Offer,
            )
            .await
            .is_ok_and(|eligibility| eligibility == RoomCommandEligibility::Offered(()))
        } else {
            state.deps.app_state.call_binding_manager().is_some()
        }
    {
        features.push(Feature::commands());
    }
}

/// Compose a room's disco#info extension forms with exactly one
/// `muc#roominfo` FORM_TYPE (#1259, XEP-0115 §5.4): the optional
/// XEP-0503 parent form, the single merged `muc#roominfo` form
/// (description + XEP-0500 slow-mode duration + optional space link),
/// and the Waddle room-metadata form. Pushes `Feature::spaces()` when
/// the room is space-linked.
fn room_disco_extension_forms(
    features: &mut Vec<Feature>,
    space_link: Option<RoomSpaceLink>,
    description: Option<&str>,
    avatar_hashes: Vec<String>,
    room_metadata_form: Element,
) -> Vec<Element> {
    let mut extensions = Vec::new();
    let mut room_info = MucRoomInfo {
        description: description.map(str::to_string),
        avatar_hashes,
        ..MucRoomInfo::default()
    };
    if let Some(link) = space_link {
        features.push(Feature::spaces());
        extensions.push(link.parent_form);
        room_info.space_pubsub_iri = Some(link.pubsub_iri);
    }
    extensions.push(room_info.to_form_element());
    extensions.push(room_metadata_form);
    extensions
}

pub(super) async fn handle_muc_disco_info<'a>(
    req: &'a DiscoInfoRequest<'a>,
    state: &WebSocketState,
) -> Option<DiscoInfoResponse<'a>> {
    // XEP-0045 §6.6 (#1265 item 10): disco addressed to an occupant JID
    // (`room@service/nick`) is rejected — <bad-request/> for
    // non-occupants (MUST), <feature-not-implemented/> for occupants
    // (pass-through unsupported) — instead of leaking room info by
    // silently stripping the resource.
    if let Some(error) = super::super::muc_occupant_disco::muc_occupant_disco_error(
        state,
        req.target_to,
        req.muc_domain,
        req.requester,
    )
    .await
    {
        return Some(DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            error,
        ));
    }

    // XEP-0045 §7.12 (#1265 item 9): reserved-nick discovery. Waddle
    // locks nicknames to identity, so a user's "reserved" nick is the
    // nick they currently occupy the room under; with no occupancy
    // there is no registered nickname and the query element is empty
    // per XEP-0030.
    //
    // A room an enrolled host-grant scope manages answers only a principal
    // its grants admit to view it, as its disco#info does, decided before
    // the room actor is read and again once it has been.
    if req.node == Some(NODE_ROOMUSER_ITEM) {
        let MucDiscoTarget::Room(room_jid) =
            classify_muc_disco_target(req.target_to, req.muc_domain)
        else {
            return None;
        };
        if let EnrolledRoomView::Unavailable = enrolled_room_view(state, &room_jid).await {
            return Some(EnrolledRoomView::Unavailable.refusal(req));
        }
        let Some(room_actor) = get_room_actor(state, &room_jid).await else {
            // A dormant channel-backed room exists but has no occupants,
            // so the requester has no reserved nick: empty query per
            // XEP-0030. A room with neither actor nor channel record
            // does not exist (#1260); a catalog FAILURE is a server
            // error, never a definitive "no such room".
            return Some(match get_managed_channel_for_room(state, &room_jid).await {
                Ok(Some(_)) => {
                    let response = build_disco_info_response(
                        req.request_iq,
                        &[],
                        &[],
                        Some(NODE_ROOMUSER_ITEM),
                    );
                    DiscoInfoResponse::iq(response)
                }
                Ok(None) => DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    item_not_found_iq_error("Requested item not found."),
                ),
                Err(error) => {
                    warn!(
                        room = %room_jid,
                        error = %error,
                        "Failed to load persisted room for reserved-nick disco"
                    );
                    DiscoInfoResponse::error(
                        req.id,
                        req.response_from,
                        req.response_to,
                        internal_server_error_iq_error("Internal server error."),
                    )
                }
            });
        };
        let reserved_nick = match room_actor
            .ask(GetSnapshot)
            .reply_timeout(RESERVED_NICK_ASK_TIMEOUT)
            .await
        {
            // Nicknames are locked to the user IDENTITY (bare JID), so
            // any of the user's resources sees the same reserved nick —
            // not only the session that joined.
            Ok(snapshot) => req.requester.and_then(|requester| {
                let requester_bare = requester.to_bare();
                snapshot
                    .room
                    .occupants
                    .values()
                    .find(|occupant| occupant.real_jid.to_bare() == requester_bare)
                    .map(|occupant| occupant.nick.clone())
            }),
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Failed to load room snapshot for reserved-nick disco"
                );
                return Some(DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    internal_server_error_iq_error("Internal server error."),
                ));
            }
        };
        let identities: Vec<Identity> = reserved_nick
            .as_deref()
            .map(|nick| vec![Identity::muc_room(Some(nick))])
            .unwrap_or_default();
        let response =
            build_disco_info_response(req.request_iq, &identities, &[], Some(NODE_ROOMUSER_ITEM));
        return Some(DiscoInfoResponse::iq(response));
    }

    let room_command_node = req.node.filter(|node| {
        *node == NODE_COMMANDS || CommandBoundary::classify(node) == CommandBoundary::MucRoom
    });

    // #757: only consult the RoomRegistryActor for targets actually on the
    // MUC service domain. A sibling component (`upload.<domain>`, …) or a JID
    // on any non-MUC domain is `NotMuc` and we defer to the next handler
    // without any room-registry I/O — otherwise a wedged actor freezes
    // disco#info for every component, not just MUC.
    let room_jid = match classify_muc_disco_target(req.target_to, req.muc_domain) {
        MucDiscoTarget::Service => {
            if room_command_node.is_some() {
                return Some(DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    item_not_found_iq_error("Requested item not found."),
                ));
            }
            let identities = vec![Identity::muc_service(Some("Waddle Chatrooms"))];
            let mut features = muc_service_features();
            features.push(Feature::replies());
            features.push(Feature::new(NS_CHANNEL_SEARCH));
            features.extend(extension_features_for_disco(state, req.domain));
            let response = build_disco_info_response(req.request_iq, &identities, &features, None);
            return Some(DiscoInfoResponse::iq(response));
        }
        MucDiscoTarget::NotMuc => return None,
        MucDiscoTarget::Room(room_jid) => room_jid,
    };

    // A room an enrolled host-grant scope manages is described only to a
    // principal its canonical grants admit to view it; to anyone else it
    // does not exist. The decision is taken again once the description is
    // built, so a description read after a revoke that committed first is
    // never sent.
    if let EnrolledRoomView::Unavailable = enrolled_room_view(state, &room_jid).await {
        return Some(EnrolledRoomView::Unavailable.refusal(req));
    }

    if let Some(node) = room_command_node {
        if req
            .request_iq
            .to()
            .is_none_or(|jid| jid.resource().is_some())
        {
            return None;
        }
        // Per-node eligibility checks room visibility before consulting call state.
        return Some(room_command_info(state, req, &room_jid, node).await);
    }

    if let Some(room_actor) = get_room_actor(state, &room_jid).await {
        let snapshot = match room_actor.ask(GetSnapshot).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Failed to load room snapshot for disco#info"
                );
                return Some(DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    internal_server_error_iq_error("Internal server error."),
                ));
            }
        };
        let generation = snapshot
            .durable_coordinates
            .map(|coordinates| coordinates.lifecycle.as_uuid())
            .unwrap_or_else(|| snapshot.occupancy_incarnation.as_uuid());
        let managed_channel = match get_managed_channel_for_room(state, &room_jid).await {
            Ok(channel) => channel,
            Err(error) => {
                warn!(room = %room_jid, error = ?error, "Failed to load managed channel for disco#info");
                return Some(DiscoInfoResponse::error(
                    req.id,
                    req.response_from,
                    req.response_to,
                    internal_server_error_iq_error("Internal server error."),
                ));
            }
        };
        let denial = match managed_channel
            .as_ref()
            .filter(|channel| channel.is_meeting())
        {
            Some(meeting) => meeting_room_discovery_denial(state, req, &room_jid, meeting).await,
            None => private_event_discovery_denial(state, req, &room_jid, Some(generation)).await,
        };
        if let Some(denial) = denial {
            return Some(denial);
        }
        let snapshot = snapshot.room;
        // XEP-0045 §10.1.1: a locked room does not (yet) exist for anyone
        // but its owner.
        if snapshot.is_locked() && !owns_room(state, req, &room_jid, &snapshot).await {
            return Some(DiscoInfoResponse::error(
                req.id,
                req.response_from,
                req.response_to,
                item_not_found_iq_error("Requested item not found."),
            ));
        }
        let channel_type = managed_channel
            .as_ref()
            .map(|channel| channel.channel_type.as_str())
            .unwrap_or(if snapshot.config.forum {
                "forum"
            } else {
                "text"
            });
        let description = managed_channel
            .as_ref()
            .and_then(|channel| channel.description.as_deref())
            .or(snapshot.config.description.as_deref());
        let room_name = if snapshot.config.group_dm {
            group_dm_shared_name(&snapshot.config.name)
        } else {
            Some(snapshot.config.name.as_str())
        };
        let identities = vec![Identity::muc_room(room_name)];
        let mut features = muc_room_features(
            waddle_xmpp_core::disco::info::RoomPersistence::from_persistent_flag(
                snapshot.config.persistent,
            ),
            waddle_xmpp_core::disco::info::RoomMembership::from_members_only_flag(
                snapshot.config.members_only,
            ),
            waddle_xmpp_core::disco::info::RoomVisibility::from_public_room_flag(
                snapshot.config.public_room,
            ),
            waddle_xmpp_core::types::Moderation::from_moderated_flag(
                snapshot.config.moderated || channel_type == "announcement",
            ),
            waddle_xmpp_core::disco::info::RoomSecurity::from_password_protected_flag(
                snapshot.config.password_protected(),
            ),
        );
        if snapshot.config.group_dm {
            features.push(Feature::new(waddle_xmpp::admin::NS_GROUP_DM_FEATURE));
        }
        if managed_channel
            .as_ref()
            .is_some_and(|channel| channel.is_meeting())
        {
            features.push(Feature::new(waddle_xmpp_core::meeting::NS_MEETING));
        }
        advertise_call_admission(state, req, &mut features);
        advertise_room_commands(
            state,
            req,
            &room_jid,
            snapshot.config.group_dm,
            &mut features,
        )
        .await;
        features.extend(extension_features_for_disco(state, req.domain));
        let space_link = room_space_link(state, &room_jid).await;
        let extensions = room_disco_extension_forms(
            &mut features,
            space_link,
            description,
            super::super::muc_avatar::room_avatar_hashes(state, &room_jid).await,
            room_metadata_form(
                channel_type,
                snapshot.config.pin_permission.as_form_value(),
                managed_channel.as_ref().and_then(|channel| {
                    waiting_room_level::of_room(state, &room_jid, Some(channel))
                }),
                // The catalog knows before an actor loaded on another node
                // is told.
                snapshot.config.archived
                    || managed_channel
                        .as_ref()
                        .is_some_and(|channel| channel.archived),
            ),
        );
        let response = build_disco_info_response_with_extensions(
            req.request_iq,
            &identities,
            &features,
            None,
            &extensions,
        );
        return Some(DiscoInfoResponse::iq(response));
    }

    if !is_muc_room_jid(state, &room_jid).await {
        return None;
    }

    let channel = match get_managed_channel_for_room(state, &room_jid).await {
        Ok(channel) => channel,
        Err(error) => {
            // A transient catalog failure must NOT read as a definitive
            // "room does not exist" (#1260 would otherwise turn DB
            // blips into 404s that clients act on).
            warn!(room = %room_jid, error = %error, "Failed to load persisted room for disco#info");
            return Some(DiscoInfoResponse::error(
                req.id,
                req.response_from,
                req.response_to,
                internal_server_error_iq_error("Internal server error."),
            ));
        }
    };
    if let Some(channel) = channel {
        // A catalog row is not an exact room-generation snapshot. Event
        // clients join before discovery; fail closed until the room is live.
        let denial = if channel.is_meeting() {
            meeting_room_discovery_denial(state, req, &room_jid, &channel).await
        } else {
            private_event_discovery_denial(state, req, &room_jid, None).await
        };
        if let Some(denial) = denial {
            return Some(denial);
        }
        let room_name = if channel.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM {
            group_dm_shared_name(&channel.name)
        } else {
            Some(channel.name.as_str())
        };
        let identities = vec![Identity::muc_room(room_name)];
        let mut features = muc_room_features(
            waddle_xmpp_core::disco::info::RoomPersistence::Persistent,
            waddle_xmpp_core::disco::info::RoomMembership::from_members_only_flag(
                channel.members_only,
            ),
            waddle_xmpp_core::disco::info::RoomVisibility::from_public_room_flag(
                channel.public_room,
            ),
            waddle_xmpp_core::types::Moderation::from_moderated_flag(
                channel.channel_type == "announcement",
            ),
            waddle_xmpp_core::disco::info::RoomSecurity::from_password_protected_flag(
                channel.room_secret.is_some(),
            ),
        );
        if channel.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM {
            features.push(Feature::new(waddle_xmpp::admin::NS_GROUP_DM_FEATURE));
        }
        if channel.is_meeting() {
            features.push(Feature::new(waddle_xmpp_core::meeting::NS_MEETING));
        }
        advertise_call_admission(state, req, &mut features);
        advertise_room_commands(
            state,
            req,
            &room_jid,
            channel.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM,
            &mut features,
        )
        .await;
        features.extend(extension_features_for_disco(state, req.domain));
        let space_link = room_space_link(state, &room_jid).await;
        // #422: read the persisted pin policy from the channel record so
        // dormant rooms advertise the truth, not the default.
        let extensions = room_disco_extension_forms(
            &mut features,
            space_link,
            channel.description.as_deref(),
            super::super::muc_avatar::room_avatar_hashes(state, &room_jid).await,
            room_metadata_form(
                &channel.channel_type,
                channel.pin_permission.as_form_value(),
                waiting_room_level::of_room(state, &room_jid, Some(&channel)),
                channel.archived,
            ),
        );
        let response = build_disco_info_response_with_extensions(
            req.request_iq,
            &identities,
            &features,
            None,
            &extensions,
        );
        return Some(DiscoInfoResponse::iq(response));
    }

    // #1260 / XEP-0045 §6.4: a localpart with no live actor and no
    // persisted channel record is a room that does not exist — return
    // <item-not-found/> instead of fabricating an open-room response.
    Some(DiscoInfoResponse::error(
        req.id,
        req.response_from,
        req.response_to,
        item_not_found_iq_error("Requested item not found."),
    ))
}

pub(super) async fn room_command_info<'a>(
    state: &WebSocketState,
    req: &DiscoInfoRequest<'a>,
    room: &BareJid,
    node: &str,
) -> DiscoInfoResponse<'a> {
    let identity = async {
        if node == NODE_COMMANDS {
            let commands = offered_room_commands(state, room, req.requester)
                .await
                .map_err(|error| match error {
                    RoomCommandError::MissingRoom => RoomCommandError::Hidden,
                    error => error,
                })?;
            if commands.is_empty() {
                return Err(RoomCommandError::Hidden);
            }
            let name = if commands.iter().any(|(node, _)| node == NS_GROUP_DM_RENAME) {
                "Group DM Commands"
            } else {
                "Room Commands"
            };
            return Ok(Identity::command_list(Some(name)));
        }

        room_command_eligibility(state, room, req.requester, node, RoomCommandStep::Offer)
            .await?
            .require_offered()?;
        let commands = state.deps.protocol.command_registry.list_commands().await;
        command_name_by_boundary(&commands, node, CommandBoundary::MucRoom)
            .map(|name| Identity::automation(Some(name)))
            .ok_or(RoomCommandError::Hidden)
    }
    .await;
    match identity {
        Ok(identity) => {
            let mut features = vec![Feature::disco_info(), Feature::commands()];
            match node {
                NODE_COMMANDS => features.push(Feature::disco_items()),
                NS_GROUP_DM_RENAME | NS_CALL_REMOVE | NS_CALL_WAITING_ROOM | NS_CALL_ADMIT
                | NS_CALL_DENY => {
                    features.push(Feature::new(DATA_FORMS_NS));
                }
                _ => {}
            }
            DiscoInfoResponse::iq(build_disco_info_response(
                req.request_iq,
                &[identity],
                &features,
                Some(node),
            ))
        }
        Err(error) => DiscoInfoResponse::error(
            req.id,
            req.response_from,
            req.response_to,
            error.stanza_error("Requested item not found."),
        ),
    }
}

/// How the gate answers for a room's disco#info.
enum EnrolledRoomView {
    /// No enrolled scope manages the room.
    Unmanaged,
    /// Whether an enrolled scope manages the room cannot be decided.
    Unavailable,
}

impl EnrolledRoomView {
    fn refusal<'a>(self, req: &'a DiscoInfoRequest<'a>) -> DiscoInfoResponse<'a> {
        let error = match self {
            Self::Unavailable => internal_server_error_iq_error("Internal server error."),
            Self::Unmanaged => item_not_found_iq_error("Requested item not found."),
        };
        DiscoInfoResponse::error(req.id, req.response_from, req.response_to, error)
    }
}

async fn enrolled_room_view(state: &WebSocketState, room_jid: &BareJid) -> EnrolledRoomView {
    use crate::permissions::host_grant::RoomGate;
    match state.deps.app_state.host_grants.room(room_jid).await {
        RoomGate::Unmanaged => EnrolledRoomView::Unmanaged,
        RoomGate::Unavailable => EnrolledRoomView::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_muc_disco_target, MucDiscoTarget};

    const MUC_DOMAIN: &str = "muc.test.local";

    #[test]
    fn bare_muc_service_domain_is_service() {
        assert_eq!(
            classify_muc_disco_target(Some(MUC_DOMAIN), MUC_DOMAIN),
            MucDiscoTarget::Service
        );
    }

    #[test]
    fn room_on_muc_domain_is_room() {
        let target = "general@muc.test.local";
        assert_eq!(
            classify_muc_disco_target(Some(target), MUC_DOMAIN),
            MucDiscoTarget::Room(target.parse().expect("valid room jid"))
        );
    }

    #[test]
    fn room_with_resource_strips_to_bare_room() {
        assert_eq!(
            classify_muc_disco_target(Some("general@muc.test.local/alice"), MUC_DOMAIN),
            MucDiscoTarget::Room("general@muc.test.local".parse().expect("valid room jid"))
        );
    }

    // #757: a sibling component domain must NOT be routed through the MUC
    // handler — otherwise its disco#info is coupled to RoomRegistryActor health.
    #[test]
    fn sibling_component_domain_is_not_muc() {
        assert_eq!(
            classify_muc_disco_target(Some("upload.test.local"), MUC_DOMAIN),
            MucDiscoTarget::NotMuc
        );
    }

    // #757: a node JID hosted on a non-MUC domain must not reach the room
    // registry either — the MUC handler only owns the MUC service domain.
    #[test]
    fn node_jid_on_other_domain_is_not_muc() {
        assert_eq!(
            classify_muc_disco_target(Some("room@chat.test.local"), MUC_DOMAIN),
            MucDiscoTarget::NotMuc
        );
    }

    #[test]
    fn absent_target_is_not_muc() {
        assert_eq!(
            classify_muc_disco_target(None, MUC_DOMAIN),
            MucDiscoTarget::NotMuc
        );
    }
    #[tokio::test]
    async fn event_planning_disco_hides_private_room_metadata_from_nonmembers() {
        use super::super::DiscoInfoRequest;
        use super::{handle_muc_disco_info, private_event_discovery_denial};
        use crate::server::routes::websocket::cleanup::get_or_create_room_actor;
        use crate::server::routes::websocket::test_state::{
            create_test_websocket_state_with_extension_manager, empty_extension_manager,
            TestStateOverrides,
        };
        use jid::{BareJid, FullJid};
        use waddle_xmpp::muc::room_actor::ChangeAffiliation;
        use waddle_xmpp::muc::RoomConfig;
        use waddle_xmpp::Affiliation;
        let state = create_test_websocket_state_with_extension_manager(
            empty_extension_manager().await,
            TestStateOverrides::default(),
        )
        .await;
        let room: BareJid = "event-london@muc.example.com".parse().expect("room");
        let owner: FullJid = "alice@example.com/web".parse().expect("owner");
        let outsider: FullJid = "bob@example.com/android".parse().expect("outsider");
        let actor = get_or_create_room_actor(
            &state,
            &room,
            RoomConfig {
                name: "Private London meetup".into(),
                description: Some("Secret trip details".into()),
                members_only: true,
                public_room: false,
                persistent: true,
                ..Default::default()
            },
            "default".into(),
            "planning".into(),
        )
        .await
        .expect("room")
        .actor_ref;
        actor
            .ask(ChangeAffiliation {
                jid: owner.to_bare(),
                affiliation: Affiliation::Owner,
            })
            .await
            .expect("owner affiliation");
        let iq = xmpp_parsers::iq::Iq::Get {
            from: Some(owner.clone().into()),
            to: Some(room.clone().into()),
            id: "private-event-disco".into(),
            payload: minidom::Element::builder("query", waddle_xmpp::disco::DISCO_INFO_NS).build(),
        };
        let req = DiscoInfoRequest {
            request_iq: &iq,
            id: "private-event-disco",
            node: None,
            target_to: Some(room.as_str()),
            requester: Some(&owner),
            domain: "example.com",
            muc_domain: "muc.example.com",
            upload_domain: "upload.example.com",
            spaces_domain: "spaces.example.com",
            community_domain: "community.example.com",
            extensions_domain: "extensions.example.com",
            push_domain: "push.example.com",
            response_from: Some(room.as_str()),
            response_to: Some(owner.as_str()),
        };
        let allowed = handle_muc_disco_info(&req, &state)
            .await
            .expect("response")
            .into_xml();
        assert!(allowed.contains("Private London meetup"), "{allowed}");
        assert!(allowed.contains("Secret trip details"));
        let outsider_req = DiscoInfoRequest {
            requester: Some(&outsider),
            response_to: Some(outsider.as_str()),
            ..req
        };
        let denied = handle_muc_disco_info(&outsider_req, &state)
            .await
            .expect("response")
            .into_xml();
        assert!(denied.contains("item-not-found"), "{denied}");
        assert!(!denied.contains("Private London meetup"));
        assert!(!denied.contains("Secret trip details"));
        assert!(
            private_event_discovery_denial(&state, &req, &room, Some(uuid::Uuid::new_v4()))
                .await
                .is_some(),
            "metadata from a replaced generation must not be disclosed"
        );
    }
}
