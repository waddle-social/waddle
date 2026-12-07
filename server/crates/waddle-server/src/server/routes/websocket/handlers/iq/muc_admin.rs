use super::{
    bad_request_iq_error, build_admin_result, build_admin_set_result, build_iq_error_xml_typed,
    build_iq_error_xml_with_payload, build_role_result, build_xmpp_error_response,
    conflict_iq_error, forbidden_iq_error, get_room_actor_result, internal_server_error_iq_error,
    iq_to_xml, is_role_change_query, item_not_found_iq_error, jid_malformed_iq_error,
    not_allowed_iq_error, not_authorized_iq_error, parse_admin_query,
    response_batch_from_inline_room_effect_frames, stanza_to_xml, warn, AdminItem, Affiliation,
    ApplyAdminItems, BareJid, FullJid, GetAdminContext, GetSnapshot, Jid, Object, ObjectType,
    Relation, ResponseBatch, Stanza, Subject, WebSocketState,
};
use crate::admin::channels::{
    acquire_room_config_lock_within, explicit_channel_affiliations_for_jids,
    reacquire_config_actor, ROOM_CONFIG_LOCK_WAIT,
};
use crate::permissions::host_grant::PrincipalEvidence;
use crate::permissions::{
    AuthzUserJid, ExclusiveRelationSwap, ReplaceExclusiveRelation, SwapExclusiveRelation,
};
use crate::room_effect_outbox::drain::InlineRoomEffectDrainSummary;
use crate::room_effect_outbox::RoomEffectOutboxError;
use crate::server::routes::websocket::handlers::iq::errors::resource_constraint_iq_error;
use std::collections::BTreeMap;

/// Upper bound on the mutating room-actor asks below. The room actor
/// awaits the durable-membership source inside its affiliation
/// handlers, so a wedged (not dead) permission actor can stall the
/// room's mailbox; without a reply timeout that stall would propagate
/// into this stanza handler and hold the connection's IQ processing
/// hostage. A timeout falls into each match's catch-all `Err` arm
/// (internal-server-error reply). Magnitude matches the
/// `REAPER_ASK_TIMEOUT` precedent in `session_janitors.rs`.
const ADMIN_ROOM_ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const ADMIN_ROOM_RECOVERY_ATTEMPTS: usize = 2;

fn admin_item_has_role_shape(item: &AdminItem) -> bool {
    item.role.is_some()
}

fn admin_item_has_affiliation_shape(item: &AdminItem) -> bool {
    item.affiliation.is_some()
}

fn has_mixed_admin_set_semantics(items: &[AdminItem]) -> bool {
    let has_role = items.iter().any(admin_item_has_role_shape);
    let has_affiliation = items.iter().any(admin_item_has_affiliation_shape);
    items
        .iter()
        .any(|item| admin_item_has_role_shape(item) && admin_item_has_affiliation_shape(item))
        || (has_role && has_affiliation)
}

fn has_incomplete_admin_set_item(items: &[AdminItem]) -> bool {
    if is_role_change_query(items) {
        return items
            .iter()
            .any(|item| item.nick.is_none() || item.role.is_none());
    }
    items
        .iter()
        .any(|item| item.jid.is_none() || item.affiliation.is_none())
}

fn channel_affiliation_relation(affiliation: Affiliation) -> Option<&'static str> {
    match affiliation {
        Affiliation::Owner => Some("owner"),
        Affiliation::Admin => Some("admin"),
        Affiliation::Member => Some("member"),
        Affiliation::Outcast => Some("outcast"),
        Affiliation::None => None,
    }
}

fn can_change_affiliation(
    sender_affiliation: Affiliation,
    target_current_affiliation: Affiliation,
    new_affiliation: Affiliation,
) -> bool {
    match new_affiliation {
        Affiliation::Owner | Affiliation::Admin => sender_affiliation == Affiliation::Owner,
        Affiliation::Member | Affiliation::None | Affiliation::Outcast
            if target_current_affiliation == Affiliation::Admin =>
        {
            sender_affiliation == Affiliation::Owner
        }
        Affiliation::Member | Affiliation::None | Affiliation::Outcast => {
            matches!(sender_affiliation, Affiliation::Owner | Affiliation::Admin)
        }
    }
}

/// A managed channel stores every affiliation as an authorization
/// relationship whose subject must be a bare account JID within the codec
/// limits. Checked for the whole batch before any state changes, so a
/// domain-only or oversized target is a client error (`jid-malformed`), not a
/// failed write halfway through the batch. Unmanaged rooms keep affiliations
/// in room state only and accept any bare JID.
fn managed_affiliation_targets_are_accounts(
    room_jid: &BareJid,
    affiliation_updates: &[(BareJid, Affiliation)],
) -> bool {
    waddle_xmpp::parse_managed_room_jid(room_jid).is_none()
        || affiliation_updates
            .iter()
            .all(|(jid, _)| AuthzUserJid::new(jid.clone()).is_ok())
}

/// Whether every target of a managed room's affiliation change is an account
/// of the room's own tenant, of another tenant of this process, or of
/// another server. A channel affiliation is a
/// tuple whose subject is the account, kept in the store of the account's
/// tenant, so a change for an account of another local tenant would rewrite
/// that tenant's grants on its own channel of the same id. Unmanaged rooms
/// keep affiliations in room state only.
fn managed_affiliation_targets_in_room_tenant(
    resolver: &crate::server::tenant_routing::TenantHostResolver,
    room_jid: &BareJid,
    affiliation_updates: &[(BareJid, Affiliation)],
) -> bool {
    if waddle_xmpp::parse_managed_room_jid(room_jid).is_none() {
        return true;
    }
    let room_tenant = resolver
        .tenant_for_muc_domain(room_jid.domain().as_str())
        .map(|tenant| resolver.tenant_key(&tenant));
    affiliation_updates.iter().all(|(jid, _)| {
        match resolver.tenant_for_account_domain(jid.domain().as_str()) {
            Some(tenant) => {
                Some(resolver.tenant_key(&tenant)) == room_tenant
                    || room_tenant
                        .as_ref()
                        .is_some_and(|room| resolver.co_hosted(&tenant.tenant_id, room.tenant_id()))
            }
            None => true,
        }
    })
}

/// The tenant whose authorization store holds `room_jid`'s affiliations.
///
/// A channel affiliation is a tuple about the room's channel, so it belongs
/// in the store of the tenant running the room's MUC service, whatever home
/// the account has: an account of another server names no tenant of its own,
/// and routing it by its address would put its grant in the default tenant's
/// store. `None` on a single-tenant deployment, whose one store is the
/// default, and when no active tenant runs the room's MUC service.
fn managed_room_tenant(
    resolver: &crate::server::tenant_routing::TenantHostResolver,
    room_jid: &BareJid,
) -> Option<waddle_broker_core::identity::TenantId> {
    if !resolver.is_multi_tenant() {
        return None;
    }
    resolver
        .tenant_for_muc_domain(room_jid.domain().as_str())
        .map(|tenant| tenant.tenant_id)
}

/// Whether `jid` may hold an affiliation in the managed room `room_jid`:
/// an account of the room's own tenant, of another tenant of this process, or of another server. An account of any other local tenant is
/// refused, as are all accounts when no tenant runs the room's MUC service.
pub(in crate::server::routes::websocket::handlers) fn managed_affiliation_target_allowed(
    resolver: &crate::server::tenant_routing::TenantHostResolver,
    room_jid: &BareJid,
    jid: &BareJid,
) -> bool {
    managed_affiliation_targets_in_room_tenant(
        resolver,
        room_jid,
        &[(jid.clone(), Affiliation::Member)],
    )
}

/// Record `affiliation` for `jid` in the authorization store of the tenant
/// running the managed room `room_jid`, refusing an account of another local
/// tenant that the room's tenant does not federate with.
pub(in crate::server::routes::websocket::handlers) async fn persist_managed_channel_affiliation(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &BareJid,
    affiliation: Affiliation,
) -> Result<(), String> {
    let channel_id = waddle_xmpp::parse_managed_room_jid(room_jid)
        .ok_or_else(|| "room is not a managed channel".to_owned())?;
    let resolver = &state.deps.app_state.tenant_resolver;
    let tenant = managed_room_tenant(resolver, room_jid);
    if resolver.is_multi_tenant()
        && (tenant.is_none() || !managed_affiliation_target_allowed(resolver, room_jid, jid))
    {
        return Err(format!(
            "{jid} is not an account the tenant of {room_jid} may grant"
        ));
    }
    let message = ReplaceExclusiveRelation {
        object: Object::new(ObjectType::Channel, channel_id),
        subject: Subject::user(jid.to_string()),
        family: CHANNEL_AFFILIATION_RELATIONS
            .into_iter()
            .map(Relation::new)
            .collect(),
        replacement: channel_affiliation_relation(affiliation).map(Relation::new),
    };
    state
        .deps
        .app_state
        .room_permissions(room_jid)
        .map_err(|error| format!("replace affiliation tuple failed: {error}"))?
        .replace_exclusive_relation(message)
        .await
        .map_err(|error| format!("replace affiliation tuple failed: {error}"))
}

/// What a room an enrolled host-grant scope manages accepts of an
/// administration set, before anything is recorded: one affiliation change
/// per request, so that what is recorded is what the room actor applies,
/// an owner or admin standing only for an account none of whose seats in
/// the room would hold the moderator role it derives on a stream that does
/// not carry it, and the moderator role only for occupants whose witness
/// honours room moderation (accounts of a served domain, and remote
/// occupants seated on a trusted home's `pkix` stream).
async fn check_host_grant_admin_items(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    items: &[AdminItem],
    affiliation_updates: &[(BareJid, Affiliation)],
) -> Result<(), Box<xmpp_parsers::stanza_error::StanzaError>> {
    if affiliation_updates.len() > 1 {
        return Err(Box::new(super::not_acceptable_iq_error(
            "This room takes one affiliation change per request.",
        )));
    }
    check_privileged_seats(state, room_jid, affiliation_updates).await?;
    check_moderator_role_items(state, room_actor, room_jid, items).await
}

/// Refuse a set that gives an owner or admin standing to an account one of
/// whose seats in the room would not honour it (ADR-0020 D8): the room
/// would make that occupant a moderator with the standing.
///
/// A remote occupant's seat is held by the replica that took its join,
/// which need not be the one that holds the room, and another replica may
/// adopt it, so the seats are read from the table every replica shares as
/// well as from this replica's own. A set is refused while that table
/// cannot be read.
async fn check_privileged_seats(
    state: &WebSocketState,
    room_jid: &BareJid,
    affiliation_updates: &[(BareJid, Affiliation)],
) -> Result<(), Box<xmpp_parsers::stanza_error::StanzaError>> {
    let global = state.deps.app_state.db_pool.global();
    for (jid, affiliation) in affiliation_updates {
        if !matches!(affiliation, Affiliation::Owner | Affiliation::Admin) {
            continue;
        }
        match super::muc_admin_host_grant::seats_honour_privilege_anywhere(
            state, global, room_jid, jid,
        )
        .await
        {
            Some(true) => {}
            Some(false) => {
                return Err(Box::new(not_allowed_iq_error(
                    "This account is in the room over a stream that does not carry owner or \
                     admin standing. Grant it once that occupant has left, or has entered over \
                     a certificate-authenticated stream of a trusted server.",
                )));
            }
            None => {
                return Err(Box::new(internal_server_error_iq_error(
                    "The seats of occupants from other servers could not be read.",
                )));
            }
        }
    }
    Ok(())
}

/// What a room no enrolled scope manages accepts of an administration set
/// under ADR-0020 D8, before its own checks: an owner or admin standing
/// only for an account of this deployment or of a trusted home none of
/// whose seats in the room would hold the moderator role it derives on a
/// stream that does not carry it, and the moderator role only for
/// occupants whose witness honours room moderation. The room's legacy
/// stores are written without asking any of this.
async fn check_legacy_admin_items(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    items: &[AdminItem],
    affiliation_updates: &[(BareJid, Affiliation)],
) -> Result<(), Box<xmpp_parsers::stanza_error::StanzaError>> {
    let privileged_refused = affiliation_updates.iter().any(|(jid, affiliation)| {
        matches!(affiliation, Affiliation::Owner | Affiliation::Admin)
            && !super::muc_admin_host_grant::privileged_standing_may_be_issued(state, room_jid, jid)
    });
    if privileged_refused {
        return Err(Box::new(not_allowed_iq_error(
            "Owner and admin standing is granted to accounts of this deployment and of its \
             trusted servers only.",
        )));
    }
    check_privileged_seats(state, room_jid, affiliation_updates).await?;
    check_moderator_role_items(state, room_actor, room_jid, items).await
}

/// Refuse a set that grants the moderator role to an occupant whose
/// witness does not honour room moderation (ADR-0020 D8).
async fn check_moderator_role_items(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    items: &[AdminItem],
) -> Result<(), Box<xmpp_parsers::stanza_error::StanzaError>> {
    let moderator_nicks: Vec<&str> = items
        .iter()
        .filter(|item| item.role == Some(waddle_xmpp::Role::Moderator))
        .filter_map(|item| item.nick.as_deref())
        .collect();
    if moderator_nicks.is_empty() {
        return Ok(());
    }
    match super::muc_admin_host_grant::occupants_may_moderate(
        state,
        room_actor,
        room_jid,
        &moderator_nicks,
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(not_allowed_iq_error(
            "The moderator role is granted to accounts of this deployment and, over a \
             certificate-authenticated stream, of its trusted servers only.",
        ))),
        Err(()) => Err(Box::new(internal_server_error_iq_error(
            "Internal server error.",
        ))),
    }
}

/// The mutually exclusive channel relations one managed affiliation occupies.
const CHANNEL_AFFILIATION_RELATIONS: [&str; 4] = ["owner", "admin", "member", "outcast"];

/// The affiliation an admin batch leaves on `jid` once every item has been
/// persisted in order: the last write wins, so `[Outcast, Member]` on one JID
/// leaves `Member`.
fn final_affiliation_of(list: &[(BareJid, Affiliation)], jid: &BareJid) -> Option<Affiliation> {
    list.iter()
        .rev()
        .find(|(candidate, _)| candidate == jid)
        .map(|(_, affiliation)| *affiliation)
}

/// Persist each target once, at its final batch value. Keep no-op final
/// values too: the authorization projection can need repair independently of
/// room memory. Original admin items still drive validation and room effects.
fn final_affiliation_writes(updates: &[(BareJid, Affiliation)]) -> Vec<(BareJid, Affiliation)> {
    let mut writes: Vec<(BareJid, Affiliation)> = Vec::new();
    for (jid, affiliation) in updates {
        if let Some((_, current)) = writes.iter_mut().find(|(target, _)| target == jid) {
            *current = *affiliation;
        } else {
            writes.push((jid.clone(), *affiliation));
        }
    }
    writes
}

/// Roll back optimistically-persisted channel tuples after the room actor
/// rejected an admin set. The actor batch itself is durable-first and
/// all-or-nothing now, so there is no room-memory compensation here.
///
/// A missing commit proves only that THIS attempt did not land. The room lock
/// is process-local, so a later owner may already have committed a newer
/// affiliation for the same JID. Each tuple is therefore restored with an
/// atomic compare-and-set in the authorization store: the pre-ask value is
/// written only while the family still holds the value this batch finally
/// wrote. A tuple that moved on keeps the later owner's value.
async fn rollback_admin_affiliations(
    state: &WebSocketState,
    managed_room: Option<&BareJid>,
    durable_previous_affiliations: &[(BareJid, Affiliation)],
    optimistic_affiliations: &[(BareJid, Affiliation)],
) {
    let Some(room_jid) = managed_room else {
        return;
    };
    let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) else {
        return;
    };
    let channel_id = channel_id.as_str();
    // A room with no authorization store has no tuple this attempt wrote.
    let Ok(permissions) = state.deps.app_state.room_permissions(room_jid) else {
        return;
    };
    let object = Object::new(ObjectType::Channel, channel_id);
    for (previous_jid, previous_affiliation) in durable_previous_affiliations {
        let Some(optimistic) = final_affiliation_of(optimistic_affiliations, previous_jid) else {
            // A snapshot alone does not mean this attempt wrote the target.
            continue;
        };
        if optimistic == *previous_affiliation {
            continue;
        }
        let swap = SwapExclusiveRelation {
            object: object.clone(),
            subject: Subject::user(previous_jid.to_string()),
            family: CHANNEL_AFFILIATION_RELATIONS
                .iter()
                .map(|relation| Relation::new(*relation))
                .collect(),
            expected: channel_affiliation_relation(optimistic).map(Relation::new),
            replacement: channel_affiliation_relation(*previous_affiliation).map(Relation::new),
        };
        let outcome = permissions.swap_exclusive_relation(swap).await;
        match outcome {
            Ok(ExclusiveRelationSwap::Swapped) => {}
            Ok(ExclusiveRelationSwap::Mismatch) => {
                warn!(
                    channel = channel_id,
                    target = %previous_jid,
                    "Managed-channel affiliation changed after this attempt wrote it; keeping the later value instead of rolling back"
                );
            }
            Err(error) => {
                warn!(
                    channel = channel_id,
                    target = %previous_jid,
                    error = %error,
                    "Could not roll back managed-channel affiliation; retaining the optimistic tuple for later reconciliation"
                );
            }
        }
    }
}

fn split_room_effect_reservation(
    reservation: &waddle_xmpp::muc::RoomEffectReservation,
    head_len: usize,
) -> (
    Option<waddle_xmpp::muc::RoomEffectReservation>,
    Option<waddle_xmpp::muc::RoomEffectReservation>,
) {
    let head_ordinals = reservation
        .ordinals
        .iter()
        .take(head_len)
        .copied()
        .collect::<Vec<_>>();
    let tail_ordinals = reservation
        .ordinals
        .iter()
        .skip(head_len)
        .copied()
        .collect::<Vec<_>>();
    let build = |ordinals: Vec<waddle_xmpp::muc::RoomEffectOrdinal>| {
        if ordinals.is_empty() {
            None
        } else {
            Some(waddle_xmpp::muc::RoomEffectReservation {
                lifecycle: reservation.lifecycle,
                revision: reservation.revision,
                ordinals,
            })
        }
    };
    (build(head_ordinals), build(tail_ordinals))
}

async fn extend_batch_with_inline_room_effect_frames(
    batch: &mut ResponseBatch,
    state: &WebSocketState,
    reservation: &waddle_xmpp::muc::RoomEffectReservation,
    initiator: Option<&FullJid>,
) -> Result<InlineRoomEffectDrainSummary, RoomEffectOutboxError> {
    let drained =
        crate::room_effect_outbox::drain::drain_reservation_inline(state, reservation, initiator)
            .await?;
    let summary = drained.summary;
    let drained = response_batch_from_inline_room_effect_frames(drained);
    batch.append_batch(drained);
    Ok(summary)
}

/// A snapshot queued after an `ApplyAdminItems` ask is ordered after that
/// mutation in the room actor's mailbox. It can therefore distinguish a
/// delivered-and-applied affiliation set from a failed delivery before the
/// optimistic managed-channel projection is rolled back.
fn affiliation_updates_match_room(
    room: &waddle_xmpp::muc::MucRoom,
    affiliation_updates: &[(BareJid, Affiliation)],
) -> bool {
    affiliation_updates
        .iter()
        .all(|(jid, affiliation)| room.affiliation(jid) == *affiliation)
}

fn final_affiliation_updates(
    before: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
) -> Vec<(BareJid, Affiliation)> {
    let mut final_affiliations: BTreeMap<BareJid, Affiliation> = before
        .all_affiliations()
        .into_iter()
        .map(|entry| (entry.jid, entry.affiliation))
        .collect();
    let mut touched_jids = Vec::new();
    for item in items {
        let (Some(jid), Some(affiliation)) = (item.jid.as_ref(), item.affiliation) else {
            continue;
        };
        if !touched_jids.contains(jid) {
            touched_jids.push(jid.clone());
        }
        if affiliation == Affiliation::None {
            final_affiliations.remove(jid);
        } else {
            final_affiliations.insert(jid.clone(), affiliation);
        }
    }
    touched_jids
        .into_iter()
        .filter_map(|jid| {
            let current = before.affiliation(&jid);
            let final_affiliation = final_affiliations
                .get(&jid)
                .copied()
                .unwrap_or(Affiliation::None);
            (current != final_affiliation).then_some((jid, final_affiliation))
        })
        .collect()
}

fn role_updates_match_room(
    before: &waddle_xmpp::muc::MucRoom,
    after: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
) -> bool {
    items.iter().all(|item| {
        let (Some(target_nick), Some(new_role)) = (item.nick.as_ref(), item.role) else {
            return false;
        };
        let Some(before_occupant) = before.occupant(target_nick) else {
            return false;
        };
        match new_role {
            waddle_xmpp::Role::None => after.occupant(target_nick).is_none(),
            _ => after.occupant(target_nick).is_some_and(|after_occupant| {
                after_occupant.real_jid == before_occupant.real_jid
                    && after_occupant.affiliation == before_occupant.affiliation
                    && after_occupant.role == new_role
            }),
        }
    })
}

fn admin_items_match_room(
    before: &waddle_xmpp::muc::MucRoom,
    after: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
) -> bool {
    if is_role_change_query(items) {
        role_updates_match_room(before, after, items)
    } else {
        let affiliation_updates = final_affiliation_updates(before, items);
        !affiliation_updates.is_empty()
            && affiliation_updates_match_room(after, &affiliation_updates)
    }
}

enum AdminReconciliationOutcome {
    Committed(waddle_xmpp::muc::room_actor::AdminItemsApplied),
    NotCommitted,
    Inconclusive,
}

fn reconcile_admin_result_from_rooms(
    before: &waddle_xmpp::muc::MucRoom,
    current_after: Option<&waddle_xmpp::muc::MucRoom>,
    recovered_after: Option<&waddle_xmpp::muc::MucRoom>,
    items: &[AdminItem],
    sender_jid: &FullJid,
    occupant_id_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    server_hats: &waddle_xmpp::xep::xep0317::ServerHats,
) -> AdminReconciliationOutcome {
    if current_after.is_some_and(|after| admin_items_match_room(before, after, items))
        || recovered_after.is_some_and(|after| admin_items_match_room(before, after, items))
    {
        return AdminReconciliationOutcome::Committed(recover_committed_admin_effects(
            before,
            items,
            sender_jid,
            occupant_id_secret,
            server_hats,
        ));
    }
    if recovered_after.is_some() {
        AdminReconciliationOutcome::NotCommitted
    } else {
        AdminReconciliationOutcome::Inconclusive
    }
}

fn derive_ambiguous_admin_commit_coordinates(
    pre_apply_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
    observed_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
) -> Option<waddle_xmpp::muc::RoomCommittedCoordinates> {
    let (Some(pre_apply_coordinates), Some(observed_coordinates)) =
        (pre_apply_coordinates, observed_coordinates)
    else {
        return None;
    };
    let expected_revision = pre_apply_coordinates.revision.next()?;
    (observed_coordinates.lifecycle == pre_apply_coordinates.lifecycle
        && observed_coordinates.revision >= expected_revision)
        .then_some(waddle_xmpp::muc::RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: expected_revision,
        })
}

fn observed_admin_coordinates_make_direct_replay_unsafe(
    pre_apply_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
    observed_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
) -> bool {
    let Some(observed_coordinates) = observed_coordinates else {
        return false;
    };
    let Some(pre_apply_coordinates) = pre_apply_coordinates else {
        return true;
    };
    observed_coordinates.lifecycle != pre_apply_coordinates.lifecycle
        || observed_coordinates.revision > pre_apply_coordinates.revision
}

async fn recover_committed_admin_effects_after_ambiguity(
    state: &WebSocketState,
    room: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
    sender_jid: &FullJid,
    occupant_id_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    pre_apply_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
    observed_coordinates: Option<waddle_xmpp::muc::RoomCommittedCoordinates>,
) -> Result<(waddle_xmpp::muc::room_actor::AdminItemsApplied, bool), RoomEffectOutboxError> {
    let mut applied = recover_committed_admin_effects(
        room,
        items,
        sender_jid,
        occupant_id_secret,
        &state.deps.app_state.server_hats,
    );
    let proven_coordinates =
        derive_ambiguous_admin_commit_coordinates(pre_apply_coordinates, observed_coordinates);
    let suppress_direct_admin_effects = !is_role_change_query(items)
        && observed_admin_coordinates_make_direct_replay_unsafe(
            pre_apply_coordinates,
            observed_coordinates,
        );
    applied.outbox_reservation = if let Some(coordinates) = proven_coordinates {
        state
            .deps
            .protocol
            .room_effect_outbox
            .reservation_for_revision(coordinates.lifecycle, coordinates.revision)
            .await?
    } else {
        None
    };
    Ok((applied, suppress_direct_admin_effects))
}

async fn recover_exact_admin_result(
    state: &WebSocketState,
    before: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
    sender_jid: &FullJid,
    mutation_attempt: waddle_xmpp::muc::AdminMutationId,
    resolution: Option<waddle_xmpp::muc::room_actor::AdminMutationResolution>,
) -> (AdminReconciliationOutcome, bool) {
    use waddle_xmpp::muc::room_actor::AdminMutationResolution;
    let coordinates = match resolution {
        Some(AdminMutationResolution::Committed {
            attempt,
            coordinates,
        }) if attempt == mutation_attempt => coordinates,
        Some(AdminMutationResolution::NotCommitted { attempt }) if attempt == mutation_attempt => {
            return (AdminReconciliationOutcome::NotCommitted, false);
        }
        _ => return (AdminReconciliationOutcome::Inconclusive, false),
    };
    match state
        .deps
        .protocol
        .room_effect_outbox
        .reservation_for_revision(coordinates.lifecycle, coordinates.revision)
        .await
    {
        Ok(reservation) => {
            let mut applied = recover_committed_admin_effects(
                before,
                items,
                sender_jid,
                &state.deps.occupant_id_secret,
                &state.deps.app_state.server_hats,
            );
            applied.outbox_reservation = reservation;
            // Only this exact durable batch's rows own delivery, even if
            // drained already or followed by another affiliation mutation.
            (AdminReconciliationOutcome::Committed(applied), true)
        }
        Err(error) => {
            warn!(room = %before.room_jid, %error, "Could not recover exact committed admin outbox reservation");
            (AdminReconciliationOutcome::Inconclusive, false)
        }
    }
}

async fn reconcile_ambiguous_admin_result(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    pre_apply_snapshot: Option<&waddle_xmpp::muc::room_actor::RoomSnapshot>,
    items: &[AdminItem],
    sender_jid: &FullJid,
    mutation_attempt: waddle_xmpp::muc::AdminMutationId,
) -> (
    Option<waddle_xmpp::muc::room_actor::AdminItemsApplied>,
    bool,
    bool,
) {
    match room_actor
        .ask(GetSnapshot)
        .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
        .await
    {
        Ok(snapshot) => match pre_apply_snapshot {
            Some(before)
                if !is_role_change_query(items)
                    && (before.durable_coordinates.is_some()
                        || snapshot.durable_coordinates.is_some()) =>
            {
                match recover_exact_admin_result(
                    state,
                    &before.room,
                    items,
                    sender_jid,
                    mutation_attempt,
                    snapshot.admin_mutation_resolution(mutation_attempt),
                )
                .await
                {
                    (AdminReconciliationOutcome::Committed(applied), suppress) => {
                        (Some(applied), false, suppress)
                    }
                    (AdminReconciliationOutcome::NotCommitted, _) => (None, true, false),
                    (AdminReconciliationOutcome::Inconclusive, _) => (None, false, false),
                }
            }
            Some(snapshot_before_apply) => match reconcile_admin_result_from_rooms(
                &snapshot_before_apply.room,
                Some(&snapshot.room),
                None,
                items,
                sender_jid,
                &state.deps.occupant_id_secret,
                &state.deps.app_state.server_hats,
            ) {
                AdminReconciliationOutcome::Committed(_) => {
                    match recover_committed_admin_effects_after_ambiguity(
                        state,
                        &snapshot_before_apply.room,
                        items,
                        sender_jid,
                        &state.deps.occupant_id_secret,
                        snapshot_before_apply.durable_coordinates,
                        snapshot.durable_coordinates,
                    )
                    .await
                    {
                        Ok((applied, suppress_direct_admin_effects)) => {
                            (Some(applied), false, suppress_direct_admin_effects)
                        }
                        Err(error) => {
                            warn!(
                                room = %room_jid,
                                error = %error,
                                "Could not recover committed MUC admin outbox reservation after ambiguous actor failure"
                            );
                            (None, false, false)
                        }
                    }
                }
                AdminReconciliationOutcome::NotCommitted => (None, true, false),
                AdminReconciliationOutcome::Inconclusive => (None, false, false),
            },
            None => (None, false, false),
        },
        Err(snapshot_error) => {
            warn!(
                room = %room_jid,
                error = ?snapshot_error,
                "Could not reconcile ambiguous MUC admin actor failure"
            );
            (None, false, false)
        }
    }
}

async fn recover_admin_result_after_actor_failure(
    state: &WebSocketState,
    room_jid: &BareJid,
    pre_apply_snapshot: &waddle_xmpp::muc::room_actor::RoomSnapshot,
    stale_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    mutation_attempt: waddle_xmpp::muc::AdminMutationId,
    items: &[AdminItem],
    sender_jid: &FullJid,
) -> (AdminReconciliationOutcome, bool) {
    let room_registry = waddle_xmpp::muc::RoomRegistry::wrap(
        crate::server::routes::websocket::handlers::tenant_stores::room_registry(state, room_jid)
            .clone(),
    );
    for attempt in 0..ADMIN_ROOM_RECOVERY_ATTEMPTS {
        if attempt > 0 {
            let _ = room_registry.retry_pending_room_releases(8).await;
        }
        // The pre-ask snapshot identifies the lifecycle, not its roster.
        // Recovery snapshots the sealed predecessor and installs that final
        // roster and departure ledger before publishing an exact successor.
        match reacquire_config_actor(
            &crate::server::routes::websocket::handlers::tenant_stores::room_registry(state, room_jid),
            room_jid,
            pre_apply_snapshot,
            stale_actor,
        )
        .await
        {
            Ok(Some(actor)) => match actor
                .ask(GetSnapshot)
                .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
                .await
            {
                Ok(snapshot) => {
                    return recover_exact_admin_result(state, &pre_apply_snapshot.room, items, sender_jid,
                        mutation_attempt, snapshot.admin_mutation_resolution(mutation_attempt)).await;
                }
                Err(error) => {
                    warn!(
                        room = %room_jid,
                        error = ?error,
                        "Failed to snapshot recovered room actor after ambiguous MUC admin outcome"
                    );
                }
            },
            Ok(None) => return (AdminReconciliationOutcome::Inconclusive, false),
            Err(
                waddle_xmpp::muc::room_registry_actor::RoomRegistryError::OwnershipReconciliationPending(
                    _,
                ),
            ) => {}
            Err(error) => {
                if matches!(error, waddle_xmpp::muc::room_registry_actor::RoomRegistryError::Timeout) {
                    let _ = crate::server::routes::websocket::handlers::tenant_stores::room_registry(state, room_jid).ask(
                        waddle_xmpp::muc::room_registry_actor::RetireUnresponsiveRoomIfExactActor {
                            room_jid: room_jid.clone(), actor_ref: stale_actor.clone(),
                        },
                    ).mailbox_timeout(ADMIN_ROOM_ASK_TIMEOUT).reply_timeout(ADMIN_ROOM_ASK_TIMEOUT).await;
                }
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Failed to reacquire room actor after ambiguous MUC admin outcome"
                );
                break;
            }
        }
    }
    (AdminReconciliationOutcome::Inconclusive, false)
}

fn all_room_sessions(room: &waddle_xmpp::muc::MucRoom) -> Vec<FullJid> {
    room.occupants
        .values()
        .flat_map(|occupant| room.occupant_sessions(&occupant.nick))
        .collect()
}

fn occupants_for_bare(
    room: &waddle_xmpp::muc::MucRoom,
    target_jid: &BareJid,
) -> Vec<waddle_xmpp::muc::Occupant> {
    room.occupants
        .values()
        .filter(|occupant| occupant.real_jid.to_bare() == *target_jid)
        .cloned()
        .collect()
}

fn session_voices(
    room: &waddle_xmpp::muc::MucRoom,
    target_jid: &BareJid,
) -> Vec<(FullJid, waddle_xmpp::Voice)> {
    let moderation = room.moderation();
    occupants_for_bare(room, target_jid)
        .into_iter()
        .flat_map(|occupant| {
            let voice = occupant.role.voice(moderation);
            room.occupant_sessions(&occupant.nick)
                .into_iter()
                .map(move |session| (session, voice))
        })
        .collect()
}

fn changed_session_voices(
    before: &[(FullJid, waddle_xmpp::Voice)],
    after: &[(FullJid, waddle_xmpp::Voice)],
) -> Vec<(FullJid, waddle_xmpp::Voice)> {
    let before_map: BTreeMap<FullJid, waddle_xmpp::Voice> = before.iter().cloned().collect();
    let after_map: BTreeMap<FullJid, waddle_xmpp::Voice> = after.iter().cloned().collect();
    after_map
        .into_iter()
        .filter(|(session, voice)| before_map.get(session) != Some(voice))
        .collect()
}

fn occupant_room_jid(room: &waddle_xmpp::muc::MucRoom, nick: &str) -> Option<FullJid> {
    match room.room_jid.with_resource_str(nick) {
        Ok(jid) => Some(jid),
        Err(error) => {
            tracing::warn!(
                room = %room.room_jid,
                nick,
                ?error,
                "recovered admin snapshot carries a nickname outside the admitted resourcepart grammar; suppressing presence replay for that occupant"
            );
            None
        }
    }
}

fn replay_affiliation_change_from_snapshot(
    room: &mut waddle_xmpp::muc::MucRoom,
    occupant_id_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    server_hats: &waddle_xmpp::xep::xep0317::ServerHats,
    target_jid: BareJid,
    new_affiliation: Affiliation,
    actor: &BareJid,
    reason: Option<&str>,
) -> waddle_xmpp::muc::room_actor::AdminItemsApplied {
    let voices_before = session_voices(room, &target_jid);
    if room
        .set_affiliation(target_jid.clone(), new_affiliation)
        .is_none()
    {
        return waddle_xmpp::muc::room_actor::AdminItemsApplied::default();
    }
    let affected_occupants = occupants_for_bare(room, &target_jid);
    if affected_occupants.is_empty() {
        return waddle_xmpp::muc::room_actor::AdminItemsApplied::default();
    }

    if new_affiliation == Affiliation::Outcast {
        let mut presence_updates = Vec::new();
        let mut removed_by_moderation = Vec::new();
        for occupant in &affected_occupants {
            let removed_sessions = room.occupant_sessions(&occupant.nick);
            let occupant_bare = occupant.real_jid.to_bare();
            if let Some(from_room_jid) = occupant_room_jid(room, &occupant.nick) {
                presence_updates.extend(all_room_sessions(room).into_iter().map(|recipient| {
                    let occupant_identity = waddle_xmpp::xep::xep0421::OccupantIdentity {
                        bare_jid: &occupant_bare,
                        real_jid: Some(&occupant.real_jid),
                        secret: occupant_id_secret,
                        hats: server_hats,
                    };
                    let is_self = removed_sessions.iter().any(|jid| jid == &recipient);
                    let presence = waddle_xmpp::muc::build_ban_presence(
                        &from_room_jid,
                        &recipient,
                        waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                        reason,
                        Some(actor),
                        &occupant_identity,
                    );
                    (recipient, presence)
                }));
            }
            removed_by_moderation.extend(removed_sessions);
        }
        for occupant in affected_occupants {
            room.remove_occupant(&occupant.nick);
        }
        return waddle_xmpp::muc::room_actor::AdminItemsApplied {
            presence_updates,
            removed_by_moderation,
            voice_changes: Vec::new(),
            outbox_reservation: None,
        };
    }

    if room.config.members_only && new_affiliation < Affiliation::Member {
        let mut presence_updates = Vec::new();
        let removed_by_moderation: Vec<FullJid> = affected_occupants
            .iter()
            .flat_map(|occupant| room.occupant_sessions(&occupant.nick))
            .collect();
        for occupant in &affected_occupants {
            let removed_sessions = room.occupant_sessions(&occupant.nick);
            let occupant_bare = occupant.real_jid.to_bare();
            if let Some(from_room_jid) = occupant_room_jid(room, &occupant.nick) {
                presence_updates.extend(all_room_sessions(room).into_iter().map(|recipient| {
                    let occupant_identity = waddle_xmpp::xep::xep0421::OccupantIdentity {
                        bare_jid: &occupant_bare,
                        real_jid: Some(&occupant.real_jid),
                        secret: occupant_id_secret,
                        hats: server_hats,
                    };
                    let is_self = removed_sessions.iter().any(|jid| jid == &recipient);
                    let presence = waddle_xmpp::muc::build_membership_removal_presence(
                        &from_room_jid,
                        &recipient,
                        "321",
                        waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                        Some(actor),
                        &occupant_identity,
                    );
                    (recipient, presence)
                }));
            }
        }
        for occupant in affected_occupants {
            room.remove_occupant(&occupant.nick);
        }
        return waddle_xmpp::muc::room_actor::AdminItemsApplied {
            presence_updates,
            removed_by_moderation,
            voice_changes: Vec::new(),
            outbox_reservation: None,
        };
    }

    let mut presence_updates = Vec::new();
    for occupant in &affected_occupants {
        let affected_sessions = room.occupant_sessions(&occupant.nick);
        let occupant_bare = occupant.real_jid.to_bare();
        if let Some(from_room_jid) = occupant_room_jid(room, &occupant.nick) {
            presence_updates.extend(all_room_sessions(room).into_iter().map(|recipient| {
                let occupant_identity = waddle_xmpp::xep::xep0421::OccupantIdentity {
                    bare_jid: &occupant_bare,
                    real_jid: Some(&occupant.real_jid),
                    secret: occupant_id_secret,
                    hats: server_hats,
                };
                let is_self = affected_sessions.iter().any(|jid| jid == &recipient);
                let presence = waddle_xmpp::muc::build_affiliation_change_presence(
                    &from_room_jid,
                    &recipient,
                    new_affiliation,
                    occupant.role,
                    waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                    &occupant_identity,
                );
                (recipient, presence)
            }));
        }
    }

    waddle_xmpp::muc::room_actor::AdminItemsApplied {
        presence_updates,
        removed_by_moderation: Vec::new(),
        voice_changes: changed_session_voices(&voices_before, &session_voices(room, &target_jid)),
        outbox_reservation: None,
    }
}

fn replay_role_change_from_snapshot(
    room: &mut waddle_xmpp::muc::MucRoom,
    occupant_id_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    server_hats: &waddle_xmpp::xep::xep0317::ServerHats,
    target_nick: &str,
    new_role: waddle_xmpp::Role,
    actor: &BareJid,
    reason: Option<&str>,
) -> waddle_xmpp::muc::room_actor::AdminItemsApplied {
    let Some(target_occupant) = room.occupant(target_nick).cloned() else {
        return waddle_xmpp::muc::room_actor::AdminItemsApplied::default();
    };
    let target_bare = target_occupant.real_jid.to_bare();
    let target_sessions = room.occupant_sessions(target_nick);
    if new_role == waddle_xmpp::Role::None {
        let mut presence_updates = Vec::new();
        if let Some(from_room_jid) = occupant_room_jid(room, target_nick) {
            for recipient in all_room_sessions(room) {
                let target_identity = waddle_xmpp::xep::xep0421::OccupantIdentity {
                    bare_jid: &target_bare,
                    real_jid: Some(&target_occupant.real_jid),
                    secret: occupant_id_secret,
                    hats: server_hats,
                };
                let is_self = target_sessions.iter().any(|jid| jid == &recipient);
                let presence = waddle_xmpp::muc::build_kick_presence(
                    &from_room_jid,
                    &recipient,
                    target_occupant.affiliation,
                    waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                    reason,
                    Some(actor),
                    &target_identity,
                );
                presence_updates.push((recipient, presence));
            }
        }
        room.remove_occupant(target_nick);
        return waddle_xmpp::muc::room_actor::AdminItemsApplied {
            presence_updates,
            removed_by_moderation: target_sessions,
            voice_changes: Vec::new(),
            outbox_reservation: None,
        };
    }

    let before_voice = target_occupant.role.voice(room.moderation());
    if let Some(occupant) = room.occupants.get_mut(target_nick) {
        occupant.role = new_role;
    }
    let new_voice = new_role.voice(room.moderation());
    let voice_changes: Vec<_> = if before_voice != new_voice {
        target_sessions
            .iter()
            .cloned()
            .map(|session| (session, new_voice))
            .collect()
    } else {
        Vec::new()
    };
    let mut presence_updates = Vec::new();
    if let Some(from_room_jid) = occupant_room_jid(room, target_nick) {
        for recipient in all_room_sessions(room) {
            let target_identity = waddle_xmpp::xep::xep0421::OccupantIdentity {
                bare_jid: &target_bare,
                real_jid: Some(&target_occupant.real_jid),
                secret: occupant_id_secret,
                hats: server_hats,
            };
            let is_self = target_sessions.iter().any(|jid| jid == &recipient);
            let presence = waddle_xmpp::muc::build_role_change_presence(
                &from_room_jid,
                &recipient,
                target_occupant.affiliation,
                new_role,
                waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                &target_identity,
            );
            presence_updates.push((recipient, presence));
        }
    }
    waddle_xmpp::muc::room_actor::AdminItemsApplied {
        presence_updates,
        removed_by_moderation: Vec::new(),
        voice_changes,
        outbox_reservation: None,
    }
}

fn recover_committed_admin_effects(
    room: &waddle_xmpp::muc::MucRoom,
    items: &[AdminItem],
    sender_jid: &FullJid,
    occupant_id_secret: &waddle_xmpp::xep::xep0421::OccupantIdSecret,
    server_hats: &waddle_xmpp::xep::xep0317::ServerHats,
) -> waddle_xmpp::muc::room_actor::AdminItemsApplied {
    let mut replay_room = room.clone();
    let actor = sender_jid.to_bare();
    let mut recovered = waddle_xmpp::muc::room_actor::AdminItemsApplied::default();
    for item in items {
        let applied = if let (Some(target_jid), Some(new_affiliation)) =
            (item.jid.clone(), item.affiliation)
        {
            replay_affiliation_change_from_snapshot(
                &mut replay_room,
                occupant_id_secret,
                server_hats,
                target_jid,
                new_affiliation,
                &actor,
                item.reason.as_deref(),
            )
        } else if let (Some(target_nick), Some(new_role)) = (item.nick.as_deref(), item.role) {
            replay_role_change_from_snapshot(
                &mut replay_room,
                occupant_id_secret,
                server_hats,
                target_nick,
                new_role,
                &actor,
                item.reason.as_deref(),
            )
        } else {
            continue;
        };
        recovered.presence_updates.extend(applied.presence_updates);
        recovered
            .removed_by_moderation
            .extend(applied.removed_by_moderation);
        recovered.voice_changes.extend(applied.voice_changes);
    }
    recovered
}

/// One occupant in a muc#admin role list: nickname, role, affiliation and
/// real JID (all Waddle rooms are non-anonymous).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdminRoleEntry {
    /// The occupant's room nickname (display text, not a JID).
    pub nick: String,
    pub role: waddle_xmpp::Role,
    pub affiliation: Affiliation,
    pub real_jid: FullJid,
}

/// Why a list GET was refused, mirroring the local stanza errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AdminListDenial {
    Forbidden,
    Internal,
}

/// A muc#admin list GET answered from the room actor, as typed data. The
/// response stanza is built from it by whichever node holds the request,
/// so a forwarded answer (#1298) carries no XML and leaves with the same
/// wire shape as a local one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AdminListAnswer {
    Affiliations(Vec<waddle_xmpp::muc::AdminAffiliationEntry>),
    Roles(Vec<AdminRoleEntry>),
    Denied(AdminListDenial),
}

impl AdminListAnswer {
    /// The response to `query`, addressed as a local response would be.
    pub(super) fn into_frame(
        self,
        query: &waddle_xmpp::muc::AdminQuery,
        requester: &FullJid,
        response_from: Option<&str>,
        response_to: Option<&str>,
    ) -> String {
        let to_jid = Jid::from(requester.clone());
        match self {
            Self::Affiliations(items) => iq_to_xml(build_admin_result(
                &query.iq_id,
                &query.room_jid,
                &to_jid,
                &items,
            )),
            Self::Roles(entries) => {
                let items: Vec<(String, waddle_xmpp::Role, Affiliation, FullJid)> = entries
                    .into_iter()
                    .map(|entry| (entry.nick, entry.role, entry.affiliation, entry.real_jid))
                    .collect();
                iq_to_xml(build_role_result(
                    &query.iq_id,
                    &query.room_jid,
                    &to_jid,
                    &items,
                ))
            }
            Self::Denied(denial) => build_iq_error_xml_typed(
                &query.iq_id,
                response_from,
                response_to,
                match denial {
                    AdminListDenial::Forbidden => forbidden_iq_error("Operation not permitted."),
                    AdminListDenial::Internal => {
                        internal_server_error_iq_error("Internal server error.")
                    }
                },
            ),
        }
    }
}

/// Answer a muc#admin list GET for a room an enrolled host-grant scope
/// manages. The role list is read from the room actor after the sender was
/// decided a moderator, so the sender is decided again once it has been
/// read: a list read after a revoke acknowledged meanwhile is not sent.
async fn answer_host_grant_admin_list_get(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room: &crate::permissions::host_grant::ManagedRoomGrants,
    sender_jid: &FullJid,
    evidence: &PrincipalEvidence,
    query: &waddle_xmpp::muc::AdminQuery,
) -> AdminListAnswer {
    use super::muc_admin_host_grant::{host_grant_affiliation_list, sender_moderates};
    use crate::permissions::host_grant::{reach_checkpoint, DecisionCheckpoint, HostGrantAction};
    if query.items.iter().any(admin_item_has_role_shape) {
        if !sender_moderates(room, sender_jid, evidence) {
            return AdminListAnswer::Denied(AdminListDenial::Forbidden);
        }
        let snapshot = match room_actor
            .ask(GetSnapshot)
            .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
            .await
        {
            Ok(snapshot) => snapshot.room,
            Err(_) => return AdminListAnswer::Denied(AdminListDenial::Internal),
        };
        reach_checkpoint(DecisionCheckpoint::AdminRoleListRead, &query.room_jid).await;
        if !state
            .deps
            .app_state
            .host_grants
            .still_allows(
                room,
                &sender_jid.to_bare(),
                evidence,
                HostGrantAction::Moderate,
            )
            .await
        {
            return AdminListAnswer::Denied(AdminListDenial::Forbidden);
        }
        let role_filter = query.items.iter().find_map(|item| item.role);
        return AdminListAnswer::Roles(
            snapshot
                .occupants
                .values()
                .filter(|occupant| role_filter.is_none_or(|role| occupant.role == role))
                .map(|occupant| AdminRoleEntry {
                    nick: occupant.nick.clone(),
                    role: occupant.role,
                    affiliation: occupant.affiliation,
                    real_jid: occupant.real_jid.clone(),
                })
                .collect(),
        );
    }
    let filter = query.items.iter().find_map(|item| item.affiliation);
    match host_grant_affiliation_list(room, sender_jid, evidence, filter) {
        Ok(list) => {
            let snapshot = match room_actor
                .ask(GetSnapshot)
                .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
                .await
            {
                Ok(snapshot) => snapshot.room,
                Err(_) => return AdminListAnswer::Denied(AdminListDenial::Internal),
            };
            AdminListAnswer::Affiliations(snapshot.affiliation_list_entries(list))
        }
        Err(_) => AdminListAnswer::Denied(AdminListDenial::Forbidden),
    }
}

/// Answer a muc#admin list GET from the room actor that owns the room.
///
/// The requester's affiliation and role come from the live actor, and so
/// does the list: durable grants plus the permission-derived affiliations
/// only the actor holds. The local path and the owner side of a forwarded
/// GET (#1298) both answer here, so a requester sees the same authorization
/// and list whichever node it is connected to.
///
/// A room an enrolled host-grant scope manages answers from its canonical
/// grants instead (`muc_admin_host_grant`): the requester's authority is
/// the standing they honour, and the affiliation lists are the recorded
/// grants. Only the role list still comes from the actor's occupants.
///
/// `evidence` is how the request reached the room: none for a session of
/// this deployment, and the stream that carried it for a remote principal,
/// whose standing is honoured as the effect boundary says (ADR-0020 D8).
pub(super) async fn answer_admin_list_get(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    sender_jid: &FullJid,
    evidence: &PrincipalEvidence,
    query: &waddle_xmpp::muc::AdminQuery,
) -> AdminListAnswer {
    match admin_list_get(state, room_actor, sender_jid, evidence, query).await {
        AdminListAnswer::Affiliations(entries) => {
            AdminListAnswer::Affiliations(with_seat_nicks(state, &query.room_jid, entries))
        }
        answer => answer,
    }
}

/// XEP-0045 §9.5: an affiliation list SHOULD carry each non-outcast's
/// `nick`. A joined user's comes from its seat. An absent account of
/// another domain than the room's tenant is always seated under its bare
/// JID (§7.2.9), so the list names it so too, and clients never have to
/// guess which of two equal localparts is which. An absent account of the
/// room's tenant picks its own nick at join, so it stays unnamed.
fn with_seat_nicks(
    state: &WebSocketState,
    room: &BareJid,
    entries: Vec<waddle_xmpp::muc::AdminAffiliationEntry>,
) -> Vec<waddle_xmpp::muc::AdminAffiliationEntry> {
    entries
        .into_iter()
        .map(|mut entry| {
            if entry.nick.is_none()
                && entry.affiliation != Affiliation::Outcast
                && !state.is_room_tenant_account(room.domain(), entry.jid.domain())
            {
                entry.nick = Some(entry.jid.to_string());
            }
            entry
        })
        .collect()
}

async fn admin_list_get(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    sender_jid: &FullJid,
    evidence: &PrincipalEvidence,
    query: &waddle_xmpp::muc::AdminQuery,
) -> AdminListAnswer {
    use crate::permissions::host_grant::RoomGate;
    match super::muc_admin_host_grant::managed_room(state, &query.room_jid).await {
        RoomGate::Unmanaged => {}
        RoomGate::Unavailable => return AdminListAnswer::Denied(AdminListDenial::Internal),
        RoomGate::Managed(room) => {
            return answer_host_grant_admin_list_get(
                state, room_actor, &room, sender_jid, evidence, query,
            )
            .await
        }
    }
    let has_role_shape = query.items.iter().any(admin_item_has_role_shape);
    // XEP-0045 §9.5: in a non-anonymous room (all Waddle rooms are
    // muc_nonanonymous) any member SHOULD be able to retrieve the
    // member list — even when not currently an occupant. Every other
    // list GET remains admin+ (#1265 item 12).
    let member_list_only = !query.items.is_empty()
        && !has_role_shape
        && query
            .items
            .iter()
            .all(|item| item.affiliation == Some(Affiliation::Member));
    let authorization = if matches!(evidence, PrincipalEvidence::NoStream) {
        waddle_xmpp::muc::room_actor::AdminListAuthorization::CheckInRoom {
            sender_jid: sender_jid.clone(),
            member_list_only,
        }
    } else {
        let context = match room_actor
            .ask(GetAdminContext {
                sender_jid: sender_jid.clone(),
            })
            .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
            .await
        {
            Ok(context) => {
                honoured_admin_context(state, &query.room_jid, sender_jid, evidence, context)
            }
            Err(_) => return AdminListAnswer::Denied(AdminListDenial::Internal),
        };
        let has_admin_affiliation =
            matches!(context.affiliation, Affiliation::Owner | Affiliation::Admin);
        let is_admin =
            has_admin_affiliation || matches!(context.role, waddle_xmpp::Role::Moderator);
        let member_list_get = member_list_only && context.affiliation >= Affiliation::Member;
        let allowed = if has_role_shape {
            is_admin
        } else {
            has_admin_affiliation || member_list_get
        };
        if !allowed {
            return AdminListAnswer::Denied(AdminListDenial::Forbidden);
        }
        waddle_xmpp::muc::room_actor::AdminListAuthorization::PreAuthorized
    };
    let filter = if has_role_shape {
        waddle_xmpp::muc::room_actor::AdminListFilter::Roles(
            query.items.iter().find_map(|item| item.role),
        )
    } else {
        waddle_xmpp::muc::room_actor::AdminListFilter::Affiliations(
            query.items.iter().find_map(|item| item.affiliation),
        )
    };
    let outcome = match room_actor
        .ask(waddle_xmpp::muc::room_actor::GetAdminList {
            authorization,
            filter,
        })
        .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
        .await
    {
        Ok(outcome) => outcome,
        Err(_) => return AdminListAnswer::Denied(AdminListDenial::Internal),
    };
    match outcome {
        waddle_xmpp::muc::room_actor::AdminListOutcome::Forbidden => {
            AdminListAnswer::Denied(AdminListDenial::Forbidden)
        }
        waddle_xmpp::muc::room_actor::AdminListOutcome::Roles(roles) => AdminListAnswer::Roles(
            roles
                .into_iter()
                .map(|item| AdminRoleEntry {
                    nick: item.nick,
                    role: item.role,
                    affiliation: item.affiliation,
                    real_jid: item.real_jid,
                })
                .collect(),
        ),
        waddle_xmpp::muc::room_actor::AdminListOutcome::Affiliations(entries) => {
            AdminListAnswer::Affiliations(entries)
        }
    }
}

/// The standing a room no enrolled scope manages gives the sender of an
/// administration request, as it is honoured for a request that reached
/// the room with `evidence` (ADR-0020 D8): as the room holds it for a
/// session of this deployment; for a remote principal an owner or admin
/// affiliation and the moderator role only for a trusted home on a `pkix`
/// stream, and nothing for a domain that is not admitted.
fn honoured_admin_context(
    state: &WebSocketState,
    room_jid: &BareJid,
    sender_jid: &FullJid,
    evidence: &PrincipalEvidence,
    mut context: waddle_xmpp::muc::room_actor::AdminContext,
) -> waddle_xmpp::muc::room_actor::AdminContext {
    use crate::server::routes::websocket::handlers::presence::{
        honoured_legacy_affiliation, principal_witness,
    };
    if matches!(evidence, PrincipalEvidence::NoStream) {
        return context;
    }
    let account = sender_jid.to_bare();
    context.affiliation = honoured_legacy_affiliation(
        state,
        room_jid,
        &account,
        evidence,
        Some(context.affiliation),
    )
    .unwrap_or(Affiliation::None);
    let moderation_honoured = principal_witness(state, room_jid, &account, evidence)
        .is_some_and(|witness| witness.privilege_honoured());
    if context.role == waddle_xmpp::Role::Moderator && !moderation_honoured {
        context.role = waddle_xmpp::Role::Participant;
    }
    context
}

/// Handle a XEP-0045 `muc#admin` request of `sender_jid`, which reached
/// the room with `evidence`: none for a session of this deployment, and
/// for a remote principal the inbound S2S stream that carried the request.
/// Every decision about the sender names that evidence.
pub(in crate::server::routes::websocket::handlers) async fn handle_muc_admin_iq(
    iq: &xmpp_parsers::iq::Iq,
    muc_domain: &str,
    state: &WebSocketState,
    sender_jid: Option<&FullJid>,
    evidence: &PrincipalEvidence,
    response_from: Option<&str>,
    response_to: Option<&str>,
) -> ResponseBatch {
    let Some(sender_jid) = sender_jid else {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            not_authorized_iq_error("Authentication required."),
        )]
        .into();
    };
    let (mut header, payload) = iq.clone().split();
    header.from = Some(Jid::from(sender_jid.clone()));
    let iq_with_from = payload.assemble(header);
    let query = match parse_admin_query(&iq_with_from, muc_domain) {
        Ok(query) => query,
        Err(error) => return vec![build_xmpp_error_response(&iq_with_from, error)].into(),
    };
    let room_actor = match get_room_actor_result(state, &query.room_jid).await {
        Ok(Some(room_actor)) => room_actor,
        Ok(None) => {
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                item_not_found_iq_error("Requested item not found."),
            )]
            .into();
        }
        Err(error) => {
            warn!(room = %query.room_jid, %error, "MUC admin room lookup failed");
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                internal_server_error_iq_error("Internal server error."),
            )]
            .into();
        }
    };
    if query.is_get {
        let answer = answer_admin_list_get(state, &room_actor, sender_jid, evidence, &query).await;
        return vec![answer.into_frame(&query, sender_jid, response_from, response_to)].into();
    }
    // A room an enrolled host-grant scope manages is administered under its
    // canonical grants (`muc_admin_host_grant`): they decide the sender's
    // authority, and an affiliation change is recorded there before the
    // room actor applies it, with no authorization relationship written
    // here and no rollback.
    let host_grant_room = {
        use crate::permissions::host_grant::RoomGate;
        match super::muc_admin_host_grant::managed_room(state, &query.room_jid).await {
            RoomGate::Unmanaged => None,
            RoomGate::Managed(room) => Some(room),
            RoomGate::Unavailable => {
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    super::service_unavailable_iq_error("The room is not available."),
                )]
                .into();
            }
        }
    };
    let Some(_config_guard) =
        acquire_room_config_lock_within(&query.room_jid, ROOM_CONFIG_LOCK_WAIT).await
    else {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            resource_constraint_iq_error("The room is being administered; try again."),
        )]
        .into();
    };
    let context = match room_actor
        .ask(GetAdminContext {
            sender_jid: sender_jid.clone(),
        })
        .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
        .await
    {
        // In a room no scope manages the standing the room holds for the
        // sender is what decides, as honoured for the request's evidence;
        // the room actor applies the request under that standing.
        Ok(context) => {
            honoured_admin_context(state, &query.room_jid, sender_jid, evidence, context)
        }
        Err(_) => {
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                internal_server_error_iq_error("Internal server error."),
            )]
            .into();
        }
    };
    let (sender_affiliation, has_admin_affiliation, is_admin) = match host_grant_room.as_ref() {
        Some(room) => {
            let moderates =
                super::muc_admin_host_grant::sender_moderates(room, sender_jid, evidence);
            (
                super::muc_admin_host_grant::sender_affiliation(room, sender_jid, evidence),
                moderates,
                moderates,
            )
        }
        None => {
            let has_admin_affiliation =
                matches!(context.affiliation, Affiliation::Owner | Affiliation::Admin);
            (
                context.affiliation,
                has_admin_affiliation,
                has_admin_affiliation || matches!(context.role, waddle_xmpp::Role::Moderator),
            )
        }
    };
    if !is_admin {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            forbidden_iq_error("Operation not permitted."),
        )]
        .into();
    }
    let room_jid = query.room_jid.clone();
    let items = query.items.clone();
    if has_mixed_admin_set_semantics(&items) {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            bad_request_iq_error("MUC admin set cannot mix role and affiliation semantics."),
        )]
        .into();
    }
    if has_incomplete_admin_set_item(&items) {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            bad_request_iq_error("Malformed MUC admin set item."),
        )]
        .into();
    }
    if !is_role_change_query(&items) && !has_admin_affiliation {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            forbidden_iq_error("Operation not permitted."),
        )]
        .into();
    }
    let affiliation_updates: Vec<(BareJid, Affiliation)> = if is_role_change_query(&items) {
        Vec::new()
    } else {
        items
            .iter()
            .filter_map(|item| item.jid.clone().zip(item.affiliation))
            .collect()
    };
    let checked = if host_grant_room.is_some() {
        check_host_grant_admin_items(state, &room_actor, &room_jid, &items, &affiliation_updates)
            .await
    } else {
        check_legacy_admin_items(state, &room_actor, &room_jid, &items, &affiliation_updates).await
    };
    if let Err(error) = checked {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            *error,
        )]
        .into();
    }
    if !managed_affiliation_targets_are_accounts(&room_jid, &affiliation_updates) {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            jid_malformed_iq_error("Channel affiliations require a bare account JID."),
        )]
        .into();
    }
    if !managed_affiliation_targets_in_room_tenant(
        &state.deps.app_state.tenant_resolver,
        &room_jid,
        &affiliation_updates,
    ) {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            forbidden_iq_error("That account belongs to another community on this server."),
        )]
        .into();
    }
    let pre_apply_snapshot = if is_role_change_query(&items) || !affiliation_updates.is_empty() {
        match room_actor
            .ask(GetSnapshot)
            .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
            .await
        {
            Ok(snapshot) => {
                let mut final_affiliations: BTreeMap<BareJid, Affiliation> = snapshot
                    .room
                    .all_affiliations()
                    .into_iter()
                    .map(|entry| (entry.jid, entry.affiliation))
                    .collect();
                let current_owner_count =
                    snapshot.room.jids_by_affiliation(Affiliation::Owner).len();
                for (jid, affiliation) in &affiliation_updates {
                    // A room an enrolled scope manages is decided by the
                    // store, under its guard, from the canonical grants;
                    // the room actor's list below is only its mirror.
                    if host_grant_room.is_some() {
                        if *affiliation == Affiliation::Outcast && *jid == sender_jid.to_bare() {
                            return vec![build_iq_error_xml_typed(
                                iq.id(),
                                response_from,
                                response_to,
                                conflict_iq_error("Cannot ban yourself from a room."),
                            )]
                            .into();
                        }
                        continue;
                    }
                    if *affiliation == Affiliation::Owner
                        && context.affiliation != Affiliation::Owner
                    {
                        return vec![build_iq_error_xml_typed(
                            iq.id(),
                            response_from,
                            response_to,
                            forbidden_iq_error("Operation not permitted."),
                        )]
                        .into();
                    }
                    if *affiliation == Affiliation::Outcast && *jid == sender_jid.to_bare() {
                        return vec![build_iq_error_xml_typed(
                            iq.id(),
                            response_from,
                            response_to,
                            conflict_iq_error("Cannot ban yourself from a room."),
                        )]
                        .into();
                    }
                    let previous_affiliation = snapshot.room.affiliation(jid);
                    if *affiliation != Affiliation::Owner
                        && previous_affiliation == Affiliation::Owner
                        && context.affiliation == Affiliation::Admin
                    {
                        return vec![build_iq_error_xml_typed(
                            iq.id(),
                            response_from,
                            response_to,
                            not_allowed_iq_error("Admins cannot change an owner's affiliation."),
                        )]
                        .into();
                    }
                    if !can_change_affiliation(
                        context.affiliation,
                        previous_affiliation,
                        *affiliation,
                    ) {
                        return vec![build_iq_error_xml_typed(
                            iq.id(),
                            response_from,
                            response_to,
                            forbidden_iq_error("Operation not permitted."),
                        )]
                        .into();
                    }
                    if *affiliation == Affiliation::None {
                        final_affiliations.remove(jid);
                    } else {
                        final_affiliations.insert(jid.clone(), *affiliation);
                    }
                }
                if host_grant_room.is_none()
                    && current_owner_count > 0
                    && !final_affiliations
                        .values()
                        .any(|affiliation| *affiliation == Affiliation::Owner)
                {
                    return vec![build_iq_error_xml_typed(
                        iq.id(),
                        response_from,
                        response_to,
                        conflict_iq_error("Cannot remove the last owner from a room."),
                    )]
                    .into();
                }
                Some(snapshot)
            }
            Err(_) => {
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    internal_server_error_iq_error("Internal server error."),
                )]
                .into();
            }
        }
    } else {
        None
    };
    // Collapse only the external projection, after validating all original
    // items. A failed duplicate write must not leave an intermediate ban.
    let affiliation_updates = final_affiliation_writes(&affiliation_updates);
    // A change the store recorded is what every admission reads; the room
    // actor only mirrors it. The repair is armed before the first change is
    // recorded, so that a batch refused part-way, or a change whose commit
    // could not be confirmed, still puts the mirror back in line with
    // whatever the store holds. Unless the actor applies every change
    // below, that happens in the background.
    let mirror_repair = host_grant_room
        .as_ref()
        .filter(|_| !affiliation_updates.is_empty())
        .map(|_| {
            super::muc_admin_host_grant::MirrorRepair::arm(
                state,
                &room_jid,
                affiliation_updates
                    .iter()
                    .map(|(jid, _)| jid.clone())
                    .collect(),
            )
        });
    let mut mirror_repair = mirror_repair;
    if let Some(room) = host_grant_room.as_ref() {
        for (index, (jid, affiliation)) in affiliation_updates.iter().enumerate() {
            if let Err(refusal) = super::muc_admin_host_grant::record_host_grant_affiliation(
                state,
                room,
                &sender_jid.to_bare(),
                evidence,
                jid,
                *affiliation,
            )
            .await
            {
                // Nothing of the batch is in the store: the mirror already
                // matches it.
                if index == 0 && !refusal.maybe_recorded {
                    if let Some(repair) = mirror_repair.take() {
                        repair.disarm();
                    }
                }
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    *refusal.error,
                )]
                .into();
            }
        }
    }
    // A room an enrolled scope manages writes no authorization relationship
    // here and so has nothing to roll back.
    let managed_channel_id =
        waddle_xmpp::parse_managed_room_jid(&room_jid).filter(|_| host_grant_room.is_none());
    let managed_room = managed_channel_id.as_ref().map(|_| room_jid.clone());
    let durable_previous_affiliations = if affiliation_updates.is_empty() {
        Vec::new()
    } else if managed_room.is_some() {
        let target_jids: Vec<BareJid> = affiliation_updates
            .iter()
            .map(|(jid, _)| jid.clone())
            .collect();
        match explicit_channel_affiliations_for_jids(&state.deps.app_state, &room_jid, target_jids)
            .await
        {
            Ok(affiliations) => affiliations,
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = %error,
                    "Failed to snapshot explicit channel affiliations before MUC admin update"
                );
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    internal_server_error_iq_error("Internal server error."),
                )]
                .into();
            }
        }
    } else {
        Vec::new()
    };
    if managed_room.is_some() {
        for (index, (jid, affiliation)) in affiliation_updates.iter().enumerate() {
            if let Err(error) =
                persist_managed_channel_affiliation(state, &room_jid, jid, *affiliation).await
            {
                warn!(
                    room = %room_jid,
                    target = %jid,
                    error = %error,
                    "Failed to persist MUC admin affiliation change before actor update"
                );
                // Include the failed write: its reply can be lost after the
                // backend commits. Later batch items were never attempted.
                rollback_admin_affiliations(
                    state,
                    managed_room.as_ref(),
                    &durable_previous_affiliations,
                    &affiliation_updates[..=index],
                )
                .await;
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    internal_server_error_iq_error("Internal server error."),
                )]
                .into();
            }
        }
    }
    let mut suppress_direct_admin_effects = false;
    let mutation_attempt = waddle_xmpp::muc::AdminMutationId::generate();
    let apply = ApplyAdminItems {
        attempt: mutation_attempt,
        sender_jid: sender_jid.clone(),
        sender_affiliation,
        sender_role: context.role,
        items,
    };
    // A request that changes roles only records nothing in the store, so
    // nothing has revalidated the sender since the grants were read: the
    // room actor asks the decision's revocation-fence ticket in the turn
    // that applies the request, and applies nothing once a newer generation
    // of the scope is installed. A request that changes an affiliation was
    // revalidated by the store under the scope's guard when it was recorded,
    // and its own commit is what moved the generation.
    let role_decision = host_grant_room
        .as_ref()
        .filter(|_| affiliation_updates.is_empty())
        .map(|room| room.fence.clone());
    let asked = match role_decision {
        Some(ticket) => {
            match room_actor
                .ask(waddle_xmpp::muc::room_actor::ApplyAdminItemsIfAdmitted {
                    apply,
                    admission: waddle_xmpp::muc::room_actor::AdmissionCheck::new(move || {
                        ticket.is_current()
                    }),
                })
                .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
                .await
            {
                Ok(Some(applied)) => Ok(applied),
                Ok(None) => {
                    return vec![build_iq_error_xml_typed(
                        iq.id(),
                        response_from,
                        response_to,
                        super::errors::resource_constraint_iq_error(
                            "The room's grants changed; try again.",
                        ),
                    )]
                    .into();
                }
                Err(error) => Err(error.map_msg(|admitted| admitted.apply)),
            }
        }
        None => {
            room_actor
                .ask(apply)
                .reply_timeout(ADMIN_ROOM_ASK_TIMEOUT)
                .await
        }
    };
    let applied = match asked {
        Ok(applied) => applied,
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::CannotRemoveLastOwner,
        )) => {
            warn!(room = %room_jid, "MUC admin set rejected because it would remove the last owner");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                conflict_iq_error("Cannot remove the last owner from a room."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::CannotAdminModifyOwner,
        )) => {
            warn!(room = %room_jid, "MUC admin set rejected because an admin tried to change an owner affiliation");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            // XEP-0045 §9.2: the denial returns <not-allowed/> "along
            // with the offending item(s)".
            return vec![build_iq_error_xml_with_payload(
                iq.id(),
                response_from,
                response_to,
                waddle_xmpp::muc::admin::build_admin_items_query(&query.items),
                not_allowed_iq_error("Admins cannot change an owner's affiliation."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::CannotModifyPrivilegedRole,
        )) => {
            warn!(room = %room_jid, "MUC admin set rejected because a non-owner tried to change an owner/admin role");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            // XEP-0045 §8.4/§9.7: the denial returns <not-allowed/>
            // "along with the offending item(s)".
            return vec![build_iq_error_xml_with_payload(
                iq.id(),
                response_from,
                response_to,
                waddle_xmpp::muc::admin::build_admin_items_query(&query.items),
                not_allowed_iq_error("Admins and moderators cannot change an owner or admin role."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::OccupantNotFound(nick),
        )) => {
            // XEP-0045 §8.2: kicking a nick that is not in the room is
            // <item-not-found/>, not <forbidden/> (#1265 item 16).
            warn!(room = %room_jid, nick = %nick, "MUC admin set targeted an absent occupant");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                item_not_found_iq_error("No such occupant in this room."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::CommitOutcomeUnknown,
        )) => {
            // Restore the exact attempt's verdict before deciding whether to
            // acknowledge the batch or roll back optimistic affiliations.
            let (reconciliation, restored_suppress_direct_admin_effects) =
                if let Some(snapshot_before_apply) = pre_apply_snapshot.as_ref() {
                    recover_admin_result_after_actor_failure(
                        state,
                        &room_jid,
                        snapshot_before_apply,
                        &room_actor,
                        mutation_attempt,
                        &query.items,
                        sender_jid,
                    )
                    .await
                } else {
                    (AdminReconciliationOutcome::Inconclusive, false)
                };
            suppress_direct_admin_effects |= restored_suppress_direct_admin_effects;
            match reconciliation {
                AdminReconciliationOutcome::Committed(applied) => {
                    warn!(room = %room_jid, "MUC admin commit outcome was ambiguous but the committed affiliation batch was reconciled");
                    applied
                }
                AdminReconciliationOutcome::NotCommitted => {
                    rollback_admin_affiliations(
                        state,
                        managed_room.as_ref(),
                        &durable_previous_affiliations,
                        &affiliation_updates,
                    )
                    .await;
                    warn!(room = %room_jid, "MUC admin commit outcome is ambiguous and the fresh actor could not prove the batch committed; restored previous managed-channel affiliations");
                    return vec![build_iq_error_xml_typed(
                        iq.id(),
                        response_from,
                        response_to,
                        resource_constraint_iq_error(
                            "This room's update outcome is being reconciled; please retry.",
                        ),
                    )]
                    .into();
                }
                AdminReconciliationOutcome::Inconclusive => {
                    warn!(room = %room_jid, "MUC admin commit outcome remains inconclusive; retaining optimistic managed-channel affiliations for later reconciliation");
                    return vec![build_iq_error_xml_typed(
                        iq.id(),
                        response_from,
                        response_to,
                        resource_constraint_iq_error(
                            "This room's update outcome is being reconciled; please retry.",
                        ),
                    )]
                    .into();
                }
            }
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::NotOwner,
        )) => {
            warn!(room = %room_jid, "MUC admin set hit a deposed room actor");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            let _ = crate::server::routes::websocket::handlers::tenant_stores::room_registry(
                state, &room_jid,
            )
            .ask(
                waddle_xmpp::muc::room_registry_actor::DemoteRoomIfExactActor {
                    room_jid: room_jid.clone(),
                    actor_ref: room_actor.clone(),
                },
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                resource_constraint_iq_error("This room is temporarily unavailable; please retry."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::OwnershipUnavailable,
        )) => {
            warn!(room = %room_jid, "MUC admin ownership verification is temporarily unavailable");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                resource_constraint_iq_error(
                    "This room's ownership cannot be verified right now; please retry.",
                ),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::PersistFailed,
        )) => {
            warn!(room = %room_jid, "MUC admin durable commit failed before apply");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                internal_server_error_iq_error("Internal server error."),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::AdminApplyError::InviteRollbackPending,
        )) => {
            // This is an explicit wait state, not a permission denial. The
            // actor did not apply the mutation, so restoring the optimistic
            // managed-channel projection is safe.
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                resource_constraint_iq_error(
                    "This room's invitation state is being reconciled; please retry.",
                ),
            )]
            .into();
        }
        Err(kameo::error::SendError::HandlerError(error)) => {
            warn!(room = %room_jid, error = %error, "MUC admin set rejected");
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                forbidden_iq_error("Operation not permitted."),
            )]
            .into();
        }
        Err(
            error @ (kameo::error::SendError::ActorNotRunning(_)
            | kameo::error::SendError::MailboxFull(_)
            | kameo::error::SendError::Timeout(Some(_))),
        ) => {
            // Kameo returns the original message for these variants, proving
            // it never reached the actor. The optimistic tuple write can be
            // safely restored without an actor-state reconciliation.
            rollback_admin_affiliations(
                state,
                managed_room.as_ref(),
                &durable_previous_affiliations,
                &affiliation_updates,
            )
            .await;
            warn!(room = %room_jid, error = ?error, "MUC admin mutation was not delivered to the actor");
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                resource_constraint_iq_error("This room is temporarily unavailable; please retry."),
            )]
            .into();
        }
        Err(error) => {
            // A non-handler failure is ambiguous: `ApplyAdminItems` may
            // already have durably committed and assigned `self.room` before
            // its reply was delayed by durable-recipient rehydration. Query a
            // mailbox-ordered snapshot before restoring the optimistic
            // managed-channel tuples. If the snapshot proves the affiliation
            // batch committed, reconstruct the caller-owned outward effects so
            // bans, membership removals, and voice changes are not dropped.
            let (recovered_applied, rollback_required, recovered_suppress_direct_admin_effects) =
                reconcile_ambiguous_admin_result(
                    state,
                    &room_actor,
                    &room_jid,
                    pre_apply_snapshot.as_ref(),
                    &query.items,
                    sender_jid,
                    mutation_attempt,
                )
                .await;
            if let Some(applied) = recovered_applied {
                suppress_direct_admin_effects = recovered_suppress_direct_admin_effects;
                warn!(room = %room_jid, error = ?error, "MUC admin actor reply was ambiguous but the committed affiliation batch was reconciled");
                applied
            } else {
                if rollback_required {
                    rollback_admin_affiliations(
                        state,
                        managed_room.as_ref(),
                        &durable_previous_affiliations,
                        &affiliation_updates,
                    )
                    .await;
                }
                warn!(room = %room_jid, error = ?error, rollback_required, "MUC admin actor result was ambiguous");
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    resource_constraint_iq_error(
                        "This room's update outcome is being reconciled; please retry.",
                    ),
                )]
                .into();
            }
        }
    };
    // The actor applied the recorded change: its mirror holds it.
    if let Some(repair) = mirror_repair {
        repair.disarm();
    }
    // XEP-0045 §8.2/§9.1 stanza ordering (#1265 item 6): the kicked/
    // banned occupant's unavailable presence goes out first, then the
    // moderator's IQ result, then the broadcast to remaining occupants.
    // The moderator's own broadcast copy rides this connection's
    // response frames AFTER the IQ result so the order is deterministic
    // on the moderator's stream.
    let result_frame = iq_to_xml(build_admin_set_result(
        iq.id(),
        &room_jid,
        &Jid::from(sender_jid.clone()),
    ));
    // A reservation exists only when a durable mutation committed effect rows
    // (clustered rooms with a durable store). Store-less rooms — including
    // durable-shaped affiliation changes without a durable store — keep
    // today's direct-broadcast path below.
    if let Some(reservation) = applied.outbox_reservation.as_ref() {
        let mut batch = ResponseBatch::default();
        let self_removal_before_result = applied.removed_by_moderation.contains(sender_jid);
        let (pre_result, post_result) = if self_removal_before_result {
            split_room_effect_reservation(reservation, 1)
        } else {
            (None, Some(reservation.clone()))
        };
        if let Some(pre_result) = pre_result.as_ref() {
            match extend_batch_with_inline_room_effect_frames(
                &mut batch,
                state,
                pre_result,
                Some(sender_jid),
            )
            .await
            {
                Ok(summary)
                    if summary.inline + summary.completed == pre_result.ordinals.len() as u64
                        && summary.requeued == 0
                        && summary.stale == 0
                        && summary.leased == 0 => {}
                Ok(summary) => {
                    warn!(
                        room = %room_jid,
                        ?summary,
                        "MUC admin inline pre-result drain could not fully inline/complete committed rows; withholding success result"
                    );
                    return ResponseBatch::default();
                }
                Err(error) => {
                    warn!(
                        room = %room_jid,
                        error = %error,
                        "MUC admin inline pre-result drain failed after committed mutation; withholding success result"
                    );
                    return ResponseBatch::default();
                }
            }
        }
        batch.frames.push(result_frame.into());
        if let Some(post_result) = post_result.as_ref() {
            if let Err(error) = extend_batch_with_inline_room_effect_frames(
                &mut batch,
                state,
                post_result,
                Some(sender_jid),
            )
            .await
            {
                warn!(
                    room = %room_jid,
                    error = %error,
                    "MUC admin inline post-result drain failed after committed mutation"
                );
            }
        }
        return batch;
    }
    if suppress_direct_admin_effects {
        return ResponseBatch::from_frames(vec![result_frame]);
    }
    let mut remaining_broadcasts = Vec::new();
    let mut self_kick_frames = Vec::new();
    let mut moderator_frames = Vec::new();
    for (recipient, presence) in applied.presence_updates {
        if applied.removed_by_moderation.contains(&recipient) {
            if recipient == *sender_jid {
                // Self-kick: the kickee IS this connection, so its
                // presence must ride the response frames BEFORE the IQ
                // result — a registry send could otherwise land after
                // the frame write and invert the §8.2 order.
                self_kick_frames.push(stanza_to_xml(&Stanza::Presence(presence)));
            } else {
                send_room_presence(state, &room_jid, &recipient, presence).await;
            }
        } else if recipient == *sender_jid {
            moderator_frames.push(stanza_to_xml(&Stanza::Presence(presence)));
        } else {
            remaining_broadcasts.push((recipient, presence));
        }
    }
    // This branch only runs when no effect reservation exists (role-only
    // changes and store-less rooms), so voice-derived media grants are
    // handler-owned here; reservation-backed drains apply them from the
    // durable effect row itself.
    super::super::super::muc_call_sfu::converge_moderation_deltas_via_sfu(
        super::super::super::muc_call_sfu::existing_sfu_for_room(state, &room_jid)
            .await
            .as_ref(),
        &room_jid,
        &applied.removed_by_moderation,
        &applied.voice_changes,
    );
    for (recipient, presence) in remaining_broadcasts {
        send_room_presence(state, &room_jid, &recipient, presence).await;
    }
    let mut frames = self_kick_frames;
    frames.push(result_frame);
    frames.extend(moderator_frames);
    ResponseBatch::from_frames(frames)
}

/// Deliver a room's presence to one of its occupants: straight to the
/// connection when this node hosts it, through the cluster otherwise. The
/// room actor may live on another node than the occupant's connection, and a
/// local registry send alone would drop the presence of such an occupant, who
/// would never learn of its role change or removal.
async fn send_room_presence(
    state: &WebSocketState,
    room_jid: &BareJid,
    recipient: &FullJid,
    presence: xmpp_parsers::presence::Presence,
) {
    let registry = &state.deps.protocol.connection_registry;
    let stanza = Stanza::Presence(presence);
    if registry
        .entry(recipient)
        .is_some_and(|entry| entry.is_locally_hosted())
    {
        let _ = registry.send_to(recipient, stanza).await;
    } else {
        crate::server::routes::websocket::handlers::presence::route_room_presence_to_occupant(
            state, room_jid, recipient, stanza,
        )
        .await;
    }
}

#[cfg(test)]
#[path = "muc_admin_recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The managed room of `channel_id` on the test MUC service.
    fn test_room(channel_id: &str) -> BareJid {
        waddle_xmpp::managed_room_jid(channel_id, "muc.example.com").expect("managed room jid")
    }
    use waddle_xmpp::muc::room_registry_actor::CreateRoom;
    use waddle_xmpp::muc::{
        MucConfigStatusCode, Occupant, RoomCommittedCoordinates, RoomConfig, RoomLifecycleState,
    };
    use waddle_xmpp::ownership::NodeIdentity;
    use waddle_xmpp::xep::xep0421::OccupantIdSecret;

    use crate::room_effect_outbox::RoomEffectEnqueue;
    use crate::server::routes::websocket::tests::{
        create_test_websocket_state, register_test_connection,
    };

    fn test_secret() -> OccupantIdSecret {
        OccupantIdSecret::try_new(b"occupant-id-secret-at-least-32-bytes".to_vec())
            .expect("test secret meets minimum length")
    }

    fn test_origin() -> crate::room_effect_outbox::RoomEffectOriginInstanceId {
        crate::room_effect_outbox::RoomEffectOriginInstanceId::try_new("origin-instance".to_owned())
            .expect("origin instance")
    }

    fn test_producing_node() -> crate::room_effect_outbox::RoomEffectProducingNode {
        crate::room_effect_outbox::RoomEffectProducingNode::from_node_identity(NodeIdentity::new(
            "node-a", "epoch-a",
        ))
    }

    fn seat(
        room: &mut waddle_xmpp::muc::MucRoom,
        nick: &str,
        jid: &str,
        affiliation: Affiliation,
        role: waddle_xmpp::Role,
    ) {
        let real_jid: FullJid = jid.parse().expect("occupant full jid");
        room.set_affiliation(real_jid.to_bare(), affiliation);
        room.add_occupant(Occupant {
            real_jid,
            nick: nick.to_string(),
            role,
            affiliation,
            is_remote: false,
            home_server: None,
        });
    }

    pub(super) async fn enqueue_recovered_admin_reservation(
        state: &WebSocketState,
        room_jid: &BareJid,
        coordinates: RoomCommittedCoordinates,
        recipient: &FullJid,
    ) -> waddle_xmpp::muc::RoomEffectReservation {
        let store = state.deps.protocol.room_effect_outbox.as_ref();
        let mut tx = store.database().begin().await.expect("transaction");
        let effects = waddle_xmpp::muc::RoomMutationEffects::config(
            room_jid.clone(),
            vec![MucConfigStatusCode::NonPrivacyConfigurationChange],
            vec![recipient.clone()],
        );
        let origin = test_origin();
        let producing_node = test_producing_node();
        let reservation = store
            .enqueue_in_tx(
                &mut tx,
                RoomEffectEnqueue {
                    lifecycle: coordinates.lifecycle,
                    revision: coordinates.revision,
                    effects: &effects,
                    origin: &origin,
                    producing_node: &producing_node,
                    now_ms: 0,
                },
            )
            .await
            .expect("enqueue recovered reservation");
        tx.commit().await.expect("commit");
        reservation
    }

    async fn enqueue_self_kick_reservation(
        state: &WebSocketState,
        room_jid: &BareJid,
        coordinates: RoomCommittedCoordinates,
        sessions: &[FullJid],
    ) -> waddle_xmpp::muc::RoomEffectReservation {
        let store = state.deps.protocol.room_effect_outbox.as_ref();
        let mut tx = store.database().begin().await.expect("transaction");
        let occupant = room_jid
            .with_resource_str("owner")
            .expect("owner nick is a valid resource");
        let occupant_bare_jid = sessions
            .first()
            .expect("self-kick reservation needs at least one session")
            .to_bare();
        let nick =
            waddle_xmpp::muc::MucOccupantNick::try_new("owner".to_owned()).expect("owner nick");
        let effects = waddle_xmpp::muc::RoomMutationEffects::admin(
            room_jid.clone(),
            sessions
                .iter()
                .cloned()
                .map(|recipient| waddle_xmpp::muc::OccupantPresenceUpdate {
                    recipient: recipient.clone(),
                    is_self: true,
                    occupant: occupant.clone(),
                    nick: nick.clone(),
                    occupant_bare_jid: occupant_bare_jid.clone(),
                    disclosed_real_jid: Some(recipient),
                    affiliation: Affiliation::Member,
                    kind: waddle_xmpp::muc::AdminPresenceKind::Kicked,
                    actor: Some("mod@example.com".parse().expect("actor bare JID")),
                    reason: None,
                })
                .collect(),
            Vec::new(),
            sessions.to_vec(),
            Vec::new(),
        );
        let origin = test_origin();
        let producing_node = test_producing_node();
        let reservation = store
            .enqueue_in_tx(
                &mut tx,
                RoomEffectEnqueue {
                    lifecycle: coordinates.lifecycle,
                    revision: coordinates.revision,
                    effects: &effects,
                    origin: &origin,
                    producing_node: &producing_node,
                    now_ms: 0,
                },
            )
            .await
            .expect("enqueue self-kick reservation");
        tx.commit().await.expect("commit");
        reservation
    }

    async fn insert_lifecycle_row(
        state: &WebSocketState,
        room_jid: &BareJid,
        coordinates: RoomCommittedCoordinates,
        state_name: RoomLifecycleState,
    ) {
        let connection = state
            .deps
            .protocol
            .room_effect_outbox
            .database()
            .guard()
            .await
            .expect("connection");
        connection
            .execute(
                "INSERT INTO clustering_muc_room_lifecycles (lifecycle_id, room_jid, revision, state) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(lifecycle_id) DO UPDATE SET room_jid = excluded.room_jid, \
                 revision = excluded.revision, state = excluded.state",
                crate::db_params![
                    coordinates.lifecycle.to_string(),
                    room_jid.to_string(),
                    coordinates.revision.as_i64(),
                    state_name.as_db_str(),
                ],
            )
            .await
            .expect("insert lifecycle");
    }

    #[test]
    fn affiliation_reconciliation_requires_every_update_in_the_actor_snapshot() {
        let room_jid: BareJid = "admin-reconciliation@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            waddle_xmpp::muc::RoomConfig::default(),
        );
        let updates = vec![(target.clone(), Affiliation::Member)];

        assert!(
            !affiliation_updates_match_room(&room, &updates),
            "an unchanged actor snapshot proves the optimistic tuple must be restored"
        );

        room.set_affiliation(target, Affiliation::Member);
        assert!(
            affiliation_updates_match_room(&room, &updates),
            "a mailbox-ordered snapshot preserves a projection that the actor committed"
        );
    }

    #[test]
    fn duplicate_affiliation_targets_reconcile_against_the_final_per_jid_intent() {
        let room_jid: BareJid = "admin-duplicate-reconciliation@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid.clone(),
            "waddle".to_string(),
            "channel".to_string(),
            waddle_xmpp::muc::RoomConfig::default(),
        );
        let mut after = before.clone();
        after.set_affiliation(target.clone(), Affiliation::Outcast);
        let items = vec![
            AdminItem {
                jid: Some(target.clone()),
                nick: None,
                affiliation: Some(Affiliation::Member),
                role: None,
                reason: None,
            },
            AdminItem {
                jid: Some(target.clone()),
                nick: None,
                affiliation: Some(Affiliation::Outcast),
                role: None,
                reason: Some("ban wins".to_string()),
            },
        ];

        assert!(
            admin_items_match_room(&before, &after, &items),
            "reconciliation must collapse duplicate bare-JID writes to the final exact intent"
        );

        let net_noop_items = vec![
            AdminItem {
                jid: Some(target.clone()),
                nick: None,
                affiliation: Some(Affiliation::Member),
                role: None,
                reason: None,
            },
            AdminItem {
                jid: Some(target),
                nick: None,
                affiliation: Some(Affiliation::None),
                role: None,
                reason: None,
            },
        ];
        assert!(
            !admin_items_match_room(&before, &before, &net_noop_items),
            "an unchanged snapshot cannot prove a duplicate-target batch that netted back to the original state"
        );
    }

    #[test]
    fn recovered_room_snapshot_can_disprove_an_ambiguous_affiliation_batch() {
        let room_jid: BareJid = "admin-recovered-failure@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            waddle_xmpp::muc::RoomConfig::default(),
        );
        let items = vec![AdminItem {
            jid: Some(target),
            nick: None,
            affiliation: Some(Affiliation::Member),
            role: None,
            reason: None,
        }];

        match reconcile_admin_result_from_rooms(
            &before,
            None,
            Some(&before),
            &items,
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        ) {
            AdminReconciliationOutcome::NotCommitted => {}
            AdminReconciliationOutcome::Committed(_) => {
                panic!("recovered durable state must not preserve stale optimistic tuples")
            }
            AdminReconciliationOutcome::Inconclusive => {
                panic!("recovered durable state is a negative proof, not an unknown")
            }
        }
    }

    #[test]
    fn recovered_room_snapshot_can_prove_an_ambiguous_affiliation_batch_committed() {
        let room_jid: BareJid = "admin-recovered-success@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            waddle_xmpp::muc::RoomConfig::default(),
        );
        let mut recovered = before.clone();
        recovered.set_affiliation(target.clone(), Affiliation::Member);
        let items = vec![AdminItem {
            jid: Some(target),
            nick: None,
            affiliation: Some(Affiliation::Member),
            role: None,
            reason: None,
        }];

        match reconcile_admin_result_from_rooms(
            &before,
            None,
            Some(&recovered),
            &items,
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        ) {
            AdminReconciliationOutcome::Committed(applied) => {
                assert!(
                    applied.removed_by_moderation.is_empty(),
                    "a committed non-removal affiliation batch should only preserve the tuple projection"
                );
            }
            AdminReconciliationOutcome::NotCommitted => {
                panic!("recovered durable state proved the final affiliation committed")
            }
            AdminReconciliationOutcome::Inconclusive => {
                panic!("recovered durable state should settle the outcome")
            }
        }
    }

    #[test]
    fn committed_ban_recovery_replays_presence_and_removal_side_effects() {
        let room_jid: BareJid = "admin-ban-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "admin",
            "admin@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "target",
            "target@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: Some("target@example.com".parse().expect("target bare jid")),
                nick: None,
                affiliation: Some(Affiliation::Outcast),
                role: None,
                reason: Some("cleanup".to_string()),
            }],
            &"admin@example.com/web".parse().expect("admin full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );
        let target_full_jid: FullJid = "target@example.com/web".parse().expect("target full jid");

        assert_eq!(
            applied.removed_by_moderation,
            vec![target_full_jid.clone()],
            "a reconciled ban must still evict the target session"
        );
        assert_eq!(
            applied.presence_updates.len(),
            2,
            "the ban must still notify both the target and the moderator"
        );
        let self_ban = applied
            .presence_updates
            .iter()
            .find(|(recipient, _)| recipient == &target_full_jid)
            .expect("self ban presence");
        let self_ban_xml = stanza_to_xml(&Stanza::Presence(self_ban.1.clone()));
        assert!(
            self_ban_xml.contains("code='301'") && self_ban_xml.contains("code='110'"),
            "the banned occupant must still receive 301 + 110 self-presence: {self_ban_xml}"
        );
    }

    #[test]
    fn committed_members_only_removal_recovery_replays_status_321_presence() {
        let room_jid: BareJid = "admin-members-only-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                members_only: true,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "admin",
            "admin@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "member",
            "member@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: Some("member@example.com".parse().expect("member bare jid")),
                nick: None,
                affiliation: Some(Affiliation::None),
                role: None,
                reason: None,
            }],
            &"admin@example.com/web".parse().expect("admin full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );
        let member_full_jid: FullJid = "member@example.com/web".parse().expect("member full jid");

        assert_eq!(
            applied.removed_by_moderation,
            vec![member_full_jid.clone()],
            "losing membership in a members-only room must still evict the session"
        );
        let self_removal = applied
            .presence_updates
            .iter()
            .find(|(recipient, _)| recipient == &member_full_jid)
            .expect("self removal presence");
        let self_removal_xml = stanza_to_xml(&Stanza::Presence(self_removal.1.clone()));
        assert!(
            self_removal_xml.contains("code='321'"),
            "members-only removal must still replay status 321: {self_removal_xml}"
        );
    }

    #[test]
    fn committed_role_reconciliation_requires_post_snapshot_to_match_exact_role_intent() {
        let room_jid: BareJid = "admin-role-reconciliation@muc.example.com"
            .parse()
            .expect("room JID");
        let mut before = waddle_xmpp::muc::MucRoom::new(
            room_jid.clone(),
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig::default(),
        );
        seat(
            &mut before,
            "target",
            "target@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let mut after = before.clone();
        assert!(
            !admin_items_match_room(
                &before,
                &after,
                &[AdminItem {
                    jid: None,
                    nick: Some("target".to_string()),
                    affiliation: None,
                    role: Some(waddle_xmpp::Role::Moderator),
                    reason: None,
                }],
            ),
            "an unchanged snapshot must not prove a role mutation committed"
        );

        after
            .occupants
            .get_mut("target")
            .expect("target occupant")
            .role = waddle_xmpp::Role::Moderator;
        assert!(
            admin_items_match_room(
                &before,
                &after,
                &[AdminItem {
                    jid: None,
                    nick: Some("target".to_string()),
                    affiliation: None,
                    role: Some(waddle_xmpp::Role::Moderator),
                    reason: None,
                }],
            ),
            "a mailbox-ordered snapshot must prove a committed devoice/promote role change"
        );

        let mut kicked = before.clone();
        kicked.remove_occupant("target");
        assert!(
            admin_items_match_room(
                &before,
                &kicked,
                &[AdminItem {
                    jid: None,
                    nick: Some("target".to_string()),
                    affiliation: None,
                    role: Some(waddle_xmpp::Role::None),
                    reason: Some("cleanup".to_string()),
                }],
            ),
            "a kicked nick disappearing from the post-apply snapshot proves the role-none commit"
        );
    }

    #[test]
    fn committed_kick_recovery_replays_presence_and_removal_side_effects() {
        let room_jid: BareJid = "admin-kick-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "admin",
            "admin@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "target",
            "target@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: None,
                nick: Some("target".to_string()),
                affiliation: None,
                role: Some(waddle_xmpp::Role::None),
                reason: Some("cleanup".to_string()),
            }],
            &"admin@example.com/web".parse().expect("admin full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );
        let target_full_jid: FullJid = "target@example.com/web".parse().expect("target full jid");

        assert_eq!(
            applied.removed_by_moderation,
            vec![target_full_jid.clone()],
            "a reconciled kick must still evict the target session"
        );
        let self_removal = applied
            .presence_updates
            .iter()
            .find(|(recipient, _)| recipient == &target_full_jid)
            .expect("self removal presence");
        let self_removal_xml = stanza_to_xml(&Stanza::Presence(self_removal.1.clone()));
        assert!(
            self_removal_xml.contains("code='307'") && self_removal_xml.contains("code='110'"),
            "kick recovery must still replay the 307 self-presence: {self_removal_xml}"
        );
    }

    #[test]
    fn committed_affiliation_voice_change_recovery_replays_voice_convergence() {
        let room_jid: BareJid = "admin-voice-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                moderated: true,
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "owner",
            "owner@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "mallory",
            "mallory@example.com/web",
            Affiliation::Admin,
            waddle_xmpp::Role::Moderator,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: Some("mallory@example.com".parse().expect("mallory bare jid")),
                nick: None,
                affiliation: Some(Affiliation::None),
                role: None,
                reason: None,
            }],
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );

        assert!(
            applied.removed_by_moderation.is_empty(),
            "an open-room demotion should not evict the occupant"
        );
        assert_eq!(
            applied.voice_changes,
            vec![(
                "mallory@example.com/web".parse().expect("mallory full jid"),
                waddle_xmpp::Voice::Muted,
            )],
            "a reconciled demotion must still re-converge the occupant's SFU voice grant"
        );
    }

    #[test]
    fn committed_role_voice_change_recovery_replays_voice_convergence() {
        let room_jid: BareJid = "admin-role-voice-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                moderated: true,
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "owner",
            "owner@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "mallory",
            "mallory@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: None,
                nick: Some("mallory".to_string()),
                affiliation: None,
                role: Some(waddle_xmpp::Role::Visitor),
                reason: None,
            }],
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );

        assert!(
            applied.removed_by_moderation.is_empty(),
            "a devoice is not a removal"
        );
        assert_eq!(
            applied.voice_changes,
            vec![(
                "mallory@example.com/web".parse().expect("mallory full jid"),
                waddle_xmpp::Voice::Muted,
            )],
            "a reconciled role demotion must still converge the occupant's SFU voice grant"
        );
    }

    #[test]
    fn committed_affiliation_recovery_skips_invalid_snapshot_nick_without_panicking() {
        let room_jid: BareJid = "admin-invalid-affiliation-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                moderated: true,
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "owner",
            "owner@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "mallory\u{0}invalid",
            "mallory@example.com/web",
            Affiliation::Admin,
            waddle_xmpp::Role::Moderator,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: Some("mallory@example.com".parse().expect("mallory bare jid")),
                nick: None,
                affiliation: Some(Affiliation::None),
                role: None,
                reason: None,
            }],
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );

        assert!(
            applied.presence_updates.is_empty(),
            "an invalid recovered nick must suppress replayed presence instead of panicking"
        );
        assert_eq!(
            applied.voice_changes,
            vec![(
                "mallory@example.com/web".parse().expect("mallory full jid"),
                waddle_xmpp::Voice::Muted,
            )],
            "recovery must still preserve the surviving occupant's voice delta"
        );
    }

    #[test]
    fn committed_role_recovery_skips_invalid_snapshot_nick_without_panicking() {
        let room_jid: BareJid = "admin-invalid-role-recovery@muc.example.com"
            .parse()
            .expect("room JID");
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig {
                moderated: true,
                members_only: false,
                ..RoomConfig::default()
            },
        );
        seat(
            &mut room,
            "owner",
            "owner@example.com/web",
            Affiliation::Owner,
            waddle_xmpp::Role::Moderator,
        );
        seat(
            &mut room,
            "mallory\u{0}invalid",
            "mallory@example.com/web",
            Affiliation::Member,
            waddle_xmpp::Role::Participant,
        );

        let applied = recover_committed_admin_effects(
            &room,
            &[AdminItem {
                jid: None,
                nick: Some("mallory\u{0}invalid".to_string()),
                affiliation: None,
                role: Some(waddle_xmpp::Role::Visitor),
                reason: None,
            }],
            &"owner@example.com/web".parse().expect("owner full jid"),
            &test_secret(),
            &waddle_xmpp::xep::xep0317::ServerHats::default(),
        );

        assert!(
            applied.presence_updates.is_empty(),
            "an invalid recovered nick must suppress role-change replay instead of panicking"
        );
        assert_eq!(
            applied.voice_changes,
            vec![(
                "mallory@example.com/web".parse().expect("mallory full jid"),
                waddle_xmpp::Voice::Muted,
            )],
            "role recovery must still preserve the occupant's voice delta"
        );
    }

    #[tokio::test]
    async fn ambiguous_admin_recovery_restores_present_outbox_reservation_by_revision() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-recovered-reservation@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid.clone(),
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig::default(),
        );
        let pre_apply_coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial(),
        };
        let committed_coordinates = RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: pre_apply_coordinates
                .revision
                .next()
                .expect("next revision"),
        };
        state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "waddle".to_owned(),
                channel_id: "channel".to_owned(),
                config: RoomConfig::default(),
            })
            .await
            .expect("acquire local room ownership");
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let reservation = enqueue_recovered_admin_reservation(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            &owner,
        )
        .await;

        let (applied, suppress_direct_admin_effects) =
            recover_committed_admin_effects_after_ambiguity(
                state.as_ref(),
                &before,
                &[AdminItem {
                    jid: Some(target),
                    nick: None,
                    affiliation: Some(Affiliation::Member),
                    role: None,
                    reason: None,
                }],
                &owner,
                &test_secret(),
                Some(pre_apply_coordinates),
                Some(committed_coordinates),
            )
            .await
            .expect("recover committed admin effects");

        assert!(suppress_direct_admin_effects);
        assert_eq!(applied.outbox_reservation, Some(reservation));
        let mut batch = ResponseBatch::default();
        let summary = extend_batch_with_inline_room_effect_frames(
            &mut batch,
            state.as_ref(),
            applied
                .outbox_reservation
                .as_ref()
                .expect("recovered reservation"),
            Some(&owner),
        )
        .await
        .expect("drain recovered reservation");
        assert_eq!(summary.inline, 1);
        assert_eq!(summary.completed, 0);
        assert_eq!(
            batch.frames.len(),
            1,
            "the recovered row must emit exactly once"
        );
        let completion = batch
            .completions
            .pop()
            .expect("recovered inline completion");
        assert!(
            crate::room_effect_outbox::drain::complete_after_write(state.as_ref(), &completion)
                .await
                .expect("complete recovered row"),
            "the drained recovered row must delete once written"
        );
    }

    #[tokio::test]
    async fn ambiguous_admin_recovery_emits_nothing_when_recovered_rows_are_already_drained() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-recovered-drained@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid.clone(),
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig::default(),
        );
        let pre_apply_coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial(),
        };
        let committed_coordinates = RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: pre_apply_coordinates
                .revision
                .next()
                .expect("next revision"),
        };
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let reservation = enqueue_recovered_admin_reservation(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            &owner,
        )
        .await;
        let key = crate::room_effect_outbox::RoomEffectKey {
            lifecycle: committed_coordinates.lifecycle,
            revision: committed_coordinates.revision,
            ordinal: reservation.ordinals[0],
        };
        let claim = state
            .deps
            .protocol
            .room_effect_outbox
            .claim_exact(&key, 0)
            .await
            .expect("claim drained row")
            .expect("claim exists");
        assert!(state
            .deps
            .protocol
            .room_effect_outbox
            .complete(&key, &claim.lease_token)
            .await
            .expect("complete drained row"));

        let (applied, suppress_direct_admin_effects) =
            recover_committed_admin_effects_after_ambiguity(
                state.as_ref(),
                &before,
                &[AdminItem {
                    jid: Some(target),
                    nick: None,
                    affiliation: Some(Affiliation::Member),
                    role: None,
                    reason: None,
                }],
                &owner,
                &test_secret(),
                Some(pre_apply_coordinates),
                Some(committed_coordinates),
            )
            .await
            .expect("recover committed admin effects");

        assert!(suppress_direct_admin_effects);
        assert!(
            applied.outbox_reservation.is_none(),
            "drained recovered rows must not trigger a direct fallback replay"
        );
        let mut batch = ResponseBatch::default();
        if let Some(reservation) = applied.outbox_reservation.as_ref() {
            let _ = extend_batch_with_inline_room_effect_frames(
                &mut batch,
                state.as_ref(),
                reservation,
                Some(&owner),
            )
            .await
            .expect("drain recovered reservation");
        }
        assert!(
            batch.frames.is_empty() && batch.completions.is_empty(),
            "already-drained recovered rows must not emit duplicate inline frames"
        );
    }

    #[tokio::test]
    async fn self_kick_preresult_ownership_lookup_failure_requeues_without_emitting_frames() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-self-kick-leased@muc.example.com"
            .parse()
            .expect("room JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial(),
        };
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let reservation =
            enqueue_recovered_admin_reservation(state.as_ref(), &room_jid, coordinates, &owner)
                .await;
        let key = crate::room_effect_outbox::RoomEffectKey {
            lifecycle: coordinates.lifecycle,
            revision: coordinates.revision,
            ordinal: reservation.ordinals[0],
        };
        state.deps.protocol.room_registry.kill();

        let mut batch = ResponseBatch::default();
        let summary = extend_batch_with_inline_room_effect_frames(
            &mut batch,
            state.as_ref(),
            &reservation,
            Some(&owner),
        )
        .await
        .expect("attempt pre-result drain");

        assert_eq!(summary.requeued, 1);
        assert_eq!(
            summary.inline + summary.completed,
            0,
            "a requeued pre-result row must not count as delivered"
        );
        assert!(
            batch.frames.is_empty() && batch.completions.is_empty(),
            "the self-kick pre-result seam must not emit success-adjacent frames while ownership lookup fails"
        );
        let retained = state
            .deps
            .protocol
            .room_effect_outbox
            .find(&key)
            .await
            .expect("find retained row")
            .expect("requeued row remains");
        assert!(retained.lease_token.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn self_kick_preresult_sibling_timeout_keeps_presence_before_result() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-self-kick-backpressured-sibling@muc.example.com"
            .parse()
            .expect("room JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let sibling: FullJid = "owner@example.com/phone".parse().expect("sibling full jid");
        let coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial(),
        };
        state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "waddle".to_owned(),
                channel_id: "channel".to_owned(),
                config: RoomConfig::default(),
            })
            .await
            .expect("acquire local room ownership");
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let (sibling_tx, mut sibling_rx) =
            tokio::sync::mpsc::channel::<waddle_xmpp::registry::OutboundStanza>(1);
        sibling_tx
            .send(waddle_xmpp::registry::OutboundStanza::new(
                Stanza::Presence(xmpp_parsers::presence::Presence::new(
                    xmpp_parsers::presence::Type::None,
                )),
            ))
            .await
            .expect("prefill sibling queue");
        register_test_connection(state.as_ref(), &sibling, sibling_tx).await;

        let reservation = enqueue_self_kick_reservation(
            state.as_ref(),
            &room_jid,
            coordinates,
            &[owner.clone(), sibling.clone()],
        )
        .await;
        let (pre_result, post_result) = split_room_effect_reservation(&reservation, 1);
        let pre_result = pre_result.expect("self-kick pre-result row");
        let mut batch = ResponseBatch::default();

        // Real time on purpose: pausing the clock makes every pool
        // acquire race the auto-advanced deadline (instant PoolTimedOut
        // under parallel load). The backpressured sibling send times out on
        // its own after LOCAL_ACCEPTANCE_TIMEOUT (~5s).
        let (summary, mut batch) = async {
            extend_batch_with_inline_room_effect_frames(
                &mut batch,
                state.as_ref(),
                &pre_result,
                Some(&owner),
            )
            .await
            .map(|summary| (summary, batch))
        }
        .await
        .expect("pre-result drain");
        assert_eq!(summary.inline, 1);
        assert_eq!(summary.completed, 0);
        assert_eq!(summary.requeued, 0);
        assert_eq!(summary.stale, 0);
        assert_eq!(summary.leased, 0);

        batch.frames.push(
            iq_to_xml(build_admin_set_result(
                "self-kick-timeout",
                &room_jid,
                &Jid::from(owner.clone()),
            ))
            .into(),
        );
        if let Some(post_result) = post_result.as_ref() {
            extend_batch_with_inline_room_effect_frames(
                &mut batch,
                state.as_ref(),
                post_result,
                Some(&owner),
            )
            .await
            .expect("post-result drain");
        }

        assert_eq!(
            batch.frames.len(),
            2,
            "the handler seam must emit self-presence before the IQ result"
        );
        let self_presence_xml = batch.frames[0].clone().into_serialized_xml();
        assert!(
            self_presence_xml.starts_with("<presence")
                && self_presence_xml.contains("code='307'")
                && self_presence_xml.contains("code='110'"),
            "the initiator must still receive the self-kick presence first: {self_presence_xml}"
        );
        let result_xml = batch.frames[1].clone().into_serialized_xml();
        assert!(
            result_xml.starts_with("<iq")
                && result_xml.contains("type='result'")
                && result_xml.contains("id='self-kick-timeout'"),
            "the IQ result must still follow the inline self-presence: {result_xml}"
        );
        sibling_rx
            .try_recv()
            .expect("the prefilled sibling frame remains queued");
        assert!(
            sibling_rx.try_recv().is_err(),
            "the timed-out sibling send must not enqueue an extra frame"
        );
        assert_eq!(
            batch.completions.len(),
            1,
            "the inline self-presence keeps one completion"
        );
        let completion = batch.completions.pop().expect("inline completion");
        assert!(
            !crate::room_effect_outbox::drain::complete_after_write(state.as_ref(), &completion)
                .await
                .expect("complete released self-kick retry"),
            "the released retry row must stay queued after the handler emits the success batch"
        );
    }

    #[tokio::test]
    async fn ambiguous_admin_recovery_restores_expected_reservation_after_later_revision_advance() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-recovered-later-revision@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid.clone(),
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig::default(),
        );
        let pre_apply_coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial(),
        };
        let committed_coordinates = RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: pre_apply_coordinates
                .revision
                .next()
                .expect("expected committed revision"),
        };
        let later_coordinates = RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: committed_coordinates
                .revision
                .next()
                .expect("later revision"),
        };
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let committed_reservation = enqueue_recovered_admin_reservation(
            state.as_ref(),
            &room_jid,
            committed_coordinates,
            &owner,
        )
        .await;
        insert_lifecycle_row(
            state.as_ref(),
            &room_jid,
            later_coordinates,
            RoomLifecycleState::Active,
        )
        .await;
        let later_reservation = enqueue_recovered_admin_reservation(
            state.as_ref(),
            &room_jid,
            later_coordinates,
            &owner,
        )
        .await;

        let (applied, suppress_direct_admin_effects) =
            recover_committed_admin_effects_after_ambiguity(
                state.as_ref(),
                &before,
                &[AdminItem {
                    jid: Some(target),
                    nick: None,
                    affiliation: Some(Affiliation::Member),
                    role: None,
                    reason: None,
                }],
                &owner,
                &test_secret(),
                Some(pre_apply_coordinates),
                Some(later_coordinates),
            )
            .await
            .expect("recover committed admin effects");

        assert!(
            suppress_direct_admin_effects,
            "any observed durable later revision must still suppress direct replay for ambiguous A"
        );
        assert_eq!(
            applied.outbox_reservation,
            Some(committed_reservation),
            "a later same-lifecycle snapshot must recover A's expected revision reservation"
        );
        assert!(
            state
                .deps
                .protocol
                .room_effect_outbox
                .find(&crate::room_effect_outbox::RoomEffectKey {
                    lifecycle: later_coordinates.lifecycle,
                    revision: later_coordinates.revision,
                    ordinal: later_reservation.ordinals[0],
                })
                .await
                .expect("find later reservation row")
                .is_some(),
            "B's later reservation must remain untouched while A is recovered"
        );
    }

    #[tokio::test]
    async fn ambiguous_admin_recovery_keeps_direct_replay_for_earlier_revision_observation() {
        let state = create_test_websocket_state().await;
        let room_jid: BareJid = "admin-recovered-earlier-revision@muc.example.com"
            .parse()
            .expect("room JID");
        let target: BareJid = "target@example.com".parse().expect("target JID");
        let owner: FullJid = "owner@example.com/web".parse().expect("owner full jid");
        let before = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle".to_string(),
            "channel".to_string(),
            RoomConfig::default(),
        );
        let pre_apply_coordinates = RoomCommittedCoordinates {
            lifecycle: waddle_xmpp::muc::RoomLifecycleId::generate(),
            revision: waddle_xmpp::muc::RoomRevision::initial()
                .next()
                .expect("second revision"),
        };
        let observed_coordinates = RoomCommittedCoordinates {
            lifecycle: pre_apply_coordinates.lifecycle,
            revision: pre_apply_coordinates.revision,
        };

        let (applied, suppress_direct_admin_effects) =
            recover_committed_admin_effects_after_ambiguity(
                state.as_ref(),
                &before,
                &[AdminItem {
                    jid: Some(target),
                    nick: None,
                    affiliation: Some(Affiliation::Member),
                    role: None,
                    reason: None,
                }],
                &owner,
                &test_secret(),
                Some(pre_apply_coordinates),
                Some(observed_coordinates),
            )
            .await
            .expect("recover committed admin effects");

        assert!(
            !suppress_direct_admin_effects,
            "the pre-apply revision is negative durable proof, so the direct replay fallback must stay enabled"
        );
        assert!(
            applied.outbox_reservation.is_none(),
            "earlier revision observations must not bind a recovered reservation"
        );
    }

    /// A missing commit proves only that this attempt did not land. A tuple a
    /// later owner moved on must not be overwritten with the pre-ask value.
    #[tokio::test]
    async fn rollback_keeps_affiliation_committed_by_a_later_owner() {
        let state = create_test_websocket_state().await;
        let channel_id = "cas-rollback-channel";
        let target: BareJid = "target@example.com".parse().expect("target");
        let moved: BareJid = "moved@example.com".parse().expect("moved");
        for jid in [&target, &moved] {
            persist_managed_channel_affiliation(
                &state,
                &test_room(channel_id),
                jid,
                Affiliation::Member,
            )
            .await
            .expect("pre-ask tuple");
        }
        let previous = vec![
            (target.clone(), Affiliation::Member),
            (moved.clone(), Affiliation::Member),
        ];
        let optimistic = vec![
            (target.clone(), Affiliation::Outcast),
            (moved.clone(), Affiliation::Outcast),
        ];
        for (jid, affiliation) in &optimistic {
            persist_managed_channel_affiliation(&state, &test_room(channel_id), jid, *affiliation)
                .await
                .expect("optimistic tuple");
        }
        // A foreign owner committed a newer affiliation before recovery ran.
        persist_managed_channel_affiliation(
            &state,
            &test_room(channel_id),
            &moved,
            Affiliation::Admin,
        )
        .await
        .expect("later owner tuple");

        rollback_admin_affiliations(&state, Some(&test_room(channel_id)), &previous, &optimistic)
            .await;

        let current = explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &test_room(channel_id),
            [target, moved],
        )
        .await
        .expect("current tuples");
        assert_eq!(
            current
                .iter()
                .map(|(_, affiliation)| *affiliation)
                .collect::<Vec<_>>(),
            vec![Affiliation::Member, Affiliation::Admin],
            "only the tuple still holding this attempt's value is restored"
        );
    }

    #[tokio::test]
    async fn failed_persistence_rolls_back_only_attempted_targets_still_holding_our_values() {
        let state = create_test_websocket_state().await;
        let channel_id = "cas-partial-persistence-channel";
        let applied: BareJid = "applied@example.com".parse().expect("applied");
        let moved: BareJid = "moved@example.com".parse().expect("moved");
        let failed: BareJid = "failed@example.com".parse().expect("failed");
        let untouched: BareJid = "untouched@example.com".parse().expect("untouched");
        let targets = [
            applied.clone(),
            moved.clone(),
            failed.clone(),
            untouched.clone(),
        ];
        let previous: Vec<_> = targets
            .iter()
            .cloned()
            .map(|jid| (jid, Affiliation::Member))
            .collect();
        let updates: Vec<_> = targets
            .iter()
            .cloned()
            .map(|jid| (jid, Affiliation::Outcast))
            .collect();
        for (jid, affiliation) in &previous {
            persist_managed_channel_affiliation(&state, &test_room(channel_id), jid, *affiliation)
                .await
                .expect("pre-ask affiliation");
        }
        // The third write committed but its reply was lost. The fourth was
        // never attempted, although its old value was already snapshotted.
        for (jid, affiliation) in &updates[..=2] {
            persist_managed_channel_affiliation(&state, &test_room(channel_id), jid, *affiliation)
                .await
                .expect("attempted write");
        }
        for jid in [&moved, &untouched] {
            persist_managed_channel_affiliation(
                &state,
                &test_room(channel_id),
                jid,
                Affiliation::Admin,
            )
            .await
            .expect("foreign newer affiliation");
        }
        rollback_admin_affiliations(
            &state,
            Some(&test_room(channel_id)),
            &previous,
            &updates[..=2],
        )
        .await;
        let current = explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &test_room(channel_id),
            targets,
        )
        .await
        .expect("current tuples");
        assert_eq!(current.into_iter().map(|(_, affiliation)| affiliation).collect::<Vec<_>>(),
            vec![Affiliation::Member, Affiliation::Admin, Affiliation::Member, Affiliation::Admin],
            "restore our applied prefix, including the ambiguous failed write, without touching newer values or unattempted targets");
    }

    async fn duplicate_projection_failure_preserves_original_affiliation(
        commit_failed_write: bool,
    ) {
        let state = create_test_websocket_state().await;
        let channel_id = "duplicate-projection-failure";
        let jid: BareJid = "target@example.com".parse().expect("jid");
        persist_managed_channel_affiliation(
            &state,
            &test_room(channel_id),
            &jid,
            Affiliation::Member,
        )
        .await
        .expect("initial member");
        let previous = vec![(jid.clone(), Affiliation::Member)];
        let requested = vec![
            (jid.clone(), Affiliation::Outcast),
            (jid.clone(), Affiliation::Admin),
        ];
        let writes = final_affiliation_writes(&requested);
        assert_eq!(
            writes,
            vec![(jid.clone(), Affiliation::Admin)],
            "the intermediate ban must never be published to the projection"
        );
        if !commit_failed_write {
            state
                .deps
                .app_state
                .db_pool
                .global()
                .execute(
                    "CREATE TRIGGER reject_duplicate_admin BEFORE INSERT ON permission_tuples \
                 WHEN NEW.relation = 'admin' BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
                )
                .await
                .expect("inject definitive failure");
        }
        let result =
            persist_managed_channel_affiliation(&state, &test_room(channel_id), &jid, writes[0].1)
                .await;
        assert_eq!(result.is_ok(), commit_failed_write);
        // Treat a successful commit as a lost reply in the ambiguous case.
        rollback_admin_affiliations(&state, Some(&test_room(channel_id)), &previous, &writes).await;
        let current = explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &test_room(channel_id),
            [jid],
        )
        .await
        .expect("current affiliation");
        assert_eq!(
            current[0].1,
            Affiliation::Member,
            "definite failure and committed-but-lost reply both preserve the original membership"
        );
    }

    #[tokio::test]
    async fn duplicate_projection_definite_failure_does_not_leave_an_intermediate_ban() {
        duplicate_projection_failure_preserves_original_affiliation(false).await;
    }

    #[tokio::test]
    async fn duplicate_projection_ambiguous_commit_rolls_back_the_final_write() {
        duplicate_projection_failure_preserves_original_affiliation(true).await;
    }

    #[test]
    fn final_projection_writes_keep_noop_values_and_target_order() {
        let first: BareJid = "first@example.com".parse().expect("first");
        let second: BareJid = "second@example.com".parse().expect("second");
        assert_eq!(
            final_affiliation_writes(&[
                (first.clone(), Affiliation::Outcast),
                (second.clone(), Affiliation::None),
                (first.clone(), Affiliation::Member),
            ]),
            vec![(first, Affiliation::Member), (second, Affiliation::None)]
        );
    }

    /// A batch may touch one JID several times; persistence applies them in
    /// order, so the rollback must compare against the final value.
    #[tokio::test]
    async fn rollback_compares_against_the_batch_final_affiliation_per_jid() {
        let state = create_test_websocket_state().await;
        let channel_id = "cas-final-value-channel";
        let target: BareJid = "target@example.com".parse().expect("target");
        // Pre-ask: no explicit affiliation. The batch wrote Outcast, then Admin.
        let previous = vec![(target.clone(), Affiliation::None)];
        let optimistic = vec![
            (target.clone(), Affiliation::Outcast),
            (target.clone(), Affiliation::Admin),
        ];
        for (jid, affiliation) in &optimistic {
            persist_managed_channel_affiliation(&state, &test_room(channel_id), jid, *affiliation)
                .await
                .expect("optimistic tuple");
        }

        rollback_admin_affiliations(&state, Some(&test_room(channel_id)), &previous, &optimistic)
            .await;

        let current = explicit_channel_affiliations_for_jids(
            &state.deps.app_state,
            &test_room(channel_id),
            [target],
        )
        .await
        .expect("current tuples");
        assert_eq!(
            current
                .iter()
                .map(|(_, affiliation)| *affiliation)
                .collect::<Vec<_>>(),
            vec![Affiliation::None],
            "the batch's own final write must be recognised and rolled back"
        );
    }
}
