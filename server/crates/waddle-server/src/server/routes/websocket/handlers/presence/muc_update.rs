//! In-room MUC presence updates from existing occupants.
//!
//! Distinct from a fresh join: the sender is already an occupant of
//! the room, so per XEP-0045 §5.1.3 / §7.7 the server reflects the
//! presence — preserving the sender's extension payloads (`<show/>`,
//! `<status/>`, and the XEP-0272 `<muji xmlns='urn:xmpp:jingle:muji:0'/>`
//! extension among them) — to every occupant.
//!
//! A `<muji/>` with contents says its sender is in the room's call. The
//! others see it once LiveKit has the sender there, which lights up the
//! "N in call" chip across the room without a second discovery
//! round-trip; until then the room holds it (`call_marker`).
//!
//! Persistence: the room actor keeps the latest `<muji/>` of each session
//! in `MucRoom.muji_state`. Later joiners pick up the ones the room shows
//! via the join-replay path (`handle_muc_join` appends each occupant's
//! `<muji/>` to the replayed presence), so a user who arrives ten seconds
//! after the call started still sees the chip.
//!
//! Conformance:
//! - XEP-0045 §5.1.3 / §7.7 — room reflects in-room presence
//!   updates to all occupants.
//! - XEP-0272 §Joining / §Leaving — `<muji>` presence is the join
//!   advertisement; its absence is the leave marker.
//! - Reflection uses the existing typed
//!   `waddle_xmpp::muc::build_occupant_presence_update` builder
//!   (server replaces `from`, strips server-controlled
//!   `<x xmlns='muc#user'>` / hats / occupant-id, then re-adds them
//!   from the room's trusted occupant table). Its `<muji/>` and
//!   `<in-call/>` are the room's own record, not the client's payload.
//! - XEP-0421 — occupant-id is regenerated from the server-known
//!   bare JID, not echoed from the client.

use jid::{BareJid, FullJid};
use tracing::{debug, warn};
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::muc::room_actor::{
    ClearMujiPresence, GuardedMujiPresenceOutcome, MarkerAdmission, UpsertInCallState,
    UpsertMujiPresence, UpsertMujiPresenceGuardedAsync,
};
use waddle_xmpp::xep::xep0272::{Muji, NS_MUJI};
use waddle_xmpp::xep::{
    parse_in_call_presence_state, replace_presence_nickname, InCallPresenceState, NS_WADDLE_IN_CALL,
};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::presence::MucPresenceErrorKind;
use xmpp_parsers::presence::Presence;

use super::super::super::{get_room_actor, stanza_to_xml};
use super::call_marker::{
    joined_check, previous_call_is_ending, start_call_thread, MarkerReflection,
};
use crate::server::routes::call_thread_end::CallThreadRoomGuard;
use crate::server::routes::websocket::handlers::iq::errors::service_unavailable_iq_error;
use crate::server::routes::websocket::handlers::iq::visitor_calls;
use crate::server::routes::websocket::waiting_room_gate::{admission_error, check_marker};
use crate::server::routes::websocket::WebSocketState;

/// Whose XEP-0172 `<nick/>` a reflected in-room presence carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresenceNickAuthority {
    /// The sender is an account of this deployment: the room replaces any
    /// nickname the client sent with the account's identity-provider
    /// display name, or removes it when the account has none.
    LocalAccount,
    /// The sender is a remote occupant: the nickname its own server relayed
    /// stays as it was sent.
    Remote,
}

/// Pull out the typed [`Muji`] element from an inbound presence's
/// payloads if it carries one. Returns `None` when the namespace
/// isn't present OR when the payload exists but fails to parse —
/// per the typed-payloads rule a malformed extension is dropped at
/// the boundary rather than coerced to a degraded form.
pub(super) fn extract_muji(presence: &Presence) -> Option<Muji> {
    presence
        .payloads
        .iter()
        .find(|elem| elem.name() == "muji" && elem.ns() == NS_MUJI)
        .and_then(|elem| Muji::try_from(elem).ok())
}

/// Pull the typed [`InCallPresenceState`] out of an inbound presence's
/// `<in-call xmlns='urn:waddle:in-call:0'>` child (#1029), defaulting to
/// the lowered state when the child is absent or fails to parse — a
/// missing/malformed marker is a cleared hand, not an error.
pub(crate) fn extract_in_call_presence_state(presence: &Presence) -> InCallPresenceState {
    presence
        .payloads
        .iter()
        .find(|elem| elem.name() == "in-call" && elem.ns() == NS_WADDLE_IN_CALL)
        .and_then(|elem| parse_in_call_presence_state(elem).ok())
        .unwrap_or_default()
}

pub(crate) fn is_muc_join_presence(presence: &Presence) -> bool {
    presence.type_ == xmpp_parsers::presence::Type::None
        && presence
            .payloads
            .iter()
            .any(|elem| elem.name() == "x" && elem.ns() == NS_MUC)
}

/// A presence that can only be a room entry: it carries the XEP-0045 join
/// payload and no XEP-0272 `<muji/>`. Muji presence is in-room presence that
/// clients stamp with the same `<x xmlns='.../muc'/>`, so a `<muji/>` child
/// marks an occupant's update, never a fresh join.
pub(super) fn is_plain_muc_join_presence(presence: &Presence) -> bool {
    is_muc_join_presence(presence) && extract_muji(presence).is_none()
}

/// Why a Muji update is refused: the gate cannot decide for the room now.
/// `None` when the update may proceed.
async fn host_grant_call_refusal(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Option<xmpp_parsers::stanza_error::StanzaError> {
    use crate::permissions::host_grant::RoomGate;
    use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};
    match state.deps.app_state.host_grants.room(room_jid).await {
        RoomGate::Unmanaged => None,
        RoomGate::Unavailable => Some(StanzaError::new(
            ErrorType::Wait,
            DefinedCondition::InternalServerError,
            "en",
            "The room could not be checked; please retry.",
        )),
    }
}

fn terminal_muji_refusal(room_jid: &BareJid, nick: &str, sender_jid: &FullJid) -> Vec<String> {
    vec![super::muc::build_muc_presence_error_xml(
        MucPresenceErrorKind::Update,
        room_jid,
        nick,
        sender_jid,
        xmpp_parsers::stanza_error::StanzaError::new(
            xmpp_parsers::stanza_error::ErrorType::Wait,
            xmpp_parsers::stanza_error::DefinedCondition::ServiceUnavailable,
            "en",
            "Previous call cleanup is pending; please retry.",
        ),
    )]
}

/// Try to broadcast an in-room presence update for an existing
/// occupant. Returns `Some(replies)` when the room actor confirmed
/// the sender is already an occupant — even if there's nothing to
/// echo back to the sender directly, the broadcast still happens
/// out-of-band via the connection registry. Returns `None` when
/// the sender is NOT yet an occupant of this room; the caller
/// falls back to `handle_muc_join` to actually let the user in.
pub(crate) async fn try_handle_muc_presence_update(
    state: &WebSocketState,
    room_jid: &BareJid,
    sender_jid: &FullJid,
    nick: &str,
    occupancy_session: waddle_xmpp_core::OccupancySessionGeneration,
    incoming: &Presence,
    nick_authority: PresenceNickAuthority,
) -> Option<Vec<String>> {
    if incoming.type_ != xmpp_parsers::presence::Type::None {
        return None;
    }

    let muji = extract_muji(incoming);
    // XEP-0045 join/rejoin presence carries `<x xmlns='.../muc'/>`.
    // On stream resume the client may replay that autojoin while the
    // room actor still has the full JID as an occupant. Treating that
    // as a Muji clear would suppress the join replay that refreshes
    // active-call state; XEP-0272 leave markers are plain available
    // presence without this MUC join payload. Check this BEFORE asking
    // the room registry for the room actor so every normal join avoids
    // an unnecessary registry round-trip.
    if is_plain_muc_join_presence(incoming) {
        return None;
    }

    let actor = get_room_actor(state, room_jid).await?;

    // XEP-0045 §7.6 (#1252): resolve the sender's authoritative nick
    // BEFORE any state mutation. An in-room presence addressed to
    // `room/<other-nick>` is a nickname-change request; Waddle locks
    // nicknames to identity, so the service MUST deny it with
    // `<not-acceptable/>` — and must do so without first tearing down
    // the sender's Muji/SFU call state (previously this path cleared
    // the call state and then dropped the stanza silently).
    let Ok(context) = actor
        .ask(waddle_xmpp::muc::room_actor::GetAdminContext {
            sender_jid: sender_jid.clone(),
        })
        .await
    else {
        return None;
    };
    let current_nick = context.nick?;
    if current_nick != nick {
        warn!(
            room = %room_jid,
            requested_nick = %nick,
            current_nick = %current_nick,
            sender = %sender_jid,
            "MUC nick change denied (nicknames locked); no call state torn down"
        );
        return Some(vec![super::muc::build_muc_presence_error_xml(
            MucPresenceErrorKind::Update,
            room_jid,
            nick,
            sender_jid,
            xmpp_parsers::stanza_error::StanzaError::new(
                xmpp_parsers::stanza_error::ErrorType::Cancel,
                xmpp_parsers::stanza_error::DefinedCondition::NotAcceptable,
                "en",
                "Nickname changes are not allowed in this room.",
            ),
        )]);
    }

    let clears_muji_presence = muji.as_ref().is_none_or(Muji::is_empty);
    // Starting, joining or preparing a call is participation in the room.
    // In a room an enrolled host-grant scope manages it needs the sender's
    // canonical `send_message`, whatever the room actor still seats them
    // with; the call-thread anchor below is built only from an admitted
    // update. Leaving a call (an empty or absent Muji) is always accepted.
    // Both the local path and the relayed ordered delivery pass here.
    if !clears_muji_presence {
        if let Some(error) = host_grant_call_refusal(state, room_jid).await {
            return Some(vec![super::muc::build_muc_presence_error_xml(
                MucPresenceErrorKind::Update,
                room_jid,
                nick,
                sender_jid,
                error,
            )]);
        }
        if !visitor_calls::in_call(state, room_jid, sender_jid) {
            let resolver = &state.deps.app_state.tenant_resolver;
            let refusal = match visitor_calls::closed_to(resolver, room_jid, &sender_jid.to_bare())
            {
                Some(error) => Some(error),
                None => match check_marker(
                    state,
                    room_jid,
                    sender_jid,
                    context.affiliation,
                    context.role,
                )
                .await
                {
                    Ok(()) => None,
                    Err(error) => Some(admission_error(&error).unwrap_or_else(|| {
                        warn!(%room_jid, %error, "Could not check the waiting room for a Muji marker");
                        service_unavailable_iq_error("Could not check the waiting room.")
                    })),
                },
            };
            if let Some(error) = refusal {
                return Some(vec![super::muc::build_muc_presence_error_xml(
                    MucPresenceErrorKind::Update,
                    room_jid,
                    nick,
                    sender_jid,
                    error,
                )]);
            }
        }
    }
    // In production the old terminal binding must release its actor-only
    // cleanup fence BEFORE the first preparing/content advertisement of the
    // next call, not after Step 2 while handling Jingle. The durable query
    // is repeated inside the actor mailbox to close the race with a new
    // terminal commit. Hold the thread-completion lock through reflection
    // and anchor registration, so a sweep cannot miss a late anchor.
    let durable_muji = if !clears_muji_presence {
        if let Some(manager) = state.deps.app_state.call_binding_manager() {
            let Ok(call_id) = waddle_sfu::CallId::try_new(room_jid.to_string()) else {
                return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
            };
            let Some(store) = manager.binding_outbox(&call_id) else {
                return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
            };
            match store.terminal_muji_pending(&call_id).await {
                Ok(true) => {
                    if let Err(error) =
                        crate::call_teardown_outbox::drain_terminal_muji_for_call(state, &call_id)
                            .await
                    {
                        warn!(%error, "could not finish terminal Muji cleanup before presence");
                        return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    warn!(%error, "could not check terminal Muji cleanup before presence");
                    return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
                }
            }
            Some((store, call_id))
        } else {
            None
        }
    } else {
        None
    };
    // XEP-0172: one name for every reflection; sibling sessions in it
    // belong to the same account as the sender.
    let mut stanza = incoming.clone();
    if nick_authority == PresenceNickAuthority::LocalAccount {
        let account = sender_jid.to_bare();
        let name = state
            .deps
            .app_state
            .account_display_names
            .resolve(&state.db_of(&account), &account)
            .await;
        replace_presence_nickname(&mut stanza, name.as_deref());
    }
    let _thread_guard = if clears_muji_presence {
        None
    } else {
        Some(CallThreadRoomGuard::acquire(state, room_jid).await)
    };
    let outcome = match muji {
        Some(muji) => {
            let upsert = UpsertMujiPresence {
                sender_jid: sender_jid.clone(),
                occupant: Some(occupancy_session),
                muji,
            };
            let fence = durable_muji.clone();
            // Asked when the room takes the marker, so a join reported later
            // finds the marker held.
            let has_joined = joined_check(state, room_jid, sender_jid);
            let unconfirmed = upsert.muji.is_active().then(|| Box::new(stanza.clone()));
            let admitted = actor
                .ask(UpsertMujiPresenceGuardedAsync {
                    upsert,
                    authorize: Box::new(move || {
                        Box::pin(async move {
                            if let Some((store, call_id)) = fence {
                                if previous_call_is_ending(&store, &call_id).await {
                                    return MarkerAdmission::Refuse;
                                }
                            }
                            match unconfirmed {
                                Some(stanza) if !has_joined(occupancy_session) => {
                                    MarkerAdmission::Hold(stanza)
                                }
                                _ => MarkerAdmission::Show,
                            }
                        })
                    }),
                })
                .await;
            match admitted {
                Ok(GuardedMujiPresenceOutcome::Applied(outcome)) => *outcome,
                // The sender WAS an occupant a moment ago (the admin-context
                // check above): it was removed or superseded by a
                // replacement in between, a handled no-op, never a rejoin
                // (#1703).
                Ok(GuardedMujiPresenceOutcome::Superseded) => return Some(Vec::new()),
                Ok(GuardedMujiPresenceOutcome::Refused) => {
                    return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
                }
                Err(error) => {
                    warn!(room = %room_jid, sender = %sender_jid, ?error, "room actor took no call marker");
                    return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
                }
            }
        }
        None => match actor
            .ask(ClearMujiPresence {
                sender_jid: sender_jid.clone(),
                occupant: Some(occupancy_session),
            })
            .await
        {
            Ok(Some(waddle_xmpp::muc::room_actor::ClearMujiPresenceOutcome::Updated(outcome))) => {
                *outcome
            }
            Ok(Some(waddle_xmpp::muc::room_actor::ClearMujiPresenceOutcome::Superseded)) => {
                // A replacement connection owns this occupancy now. `None`
                // would fall through to the JOIN path and let the stale
                // connection overwrite the replacement's generation, so this
                // is a handled no-op instead (#1703).
                debug!(
                    room = %room_jid,
                    nick = %nick,
                    sender = %sender_jid,
                    "ignored Muji clear from a superseded connection"
                );
                return Some(Vec::new());
            }
            Ok(None) => return None,
            Err(error) => {
                warn!(
                    room = %room_jid,
                    nick = %nick,
                    sender = %sender_jid,
                    error = ?error,
                    "Failed to clear MUC Muji presence; falling back to join path"
                );
                return None;
            }
        },
    };
    if clears_muji_presence {
        // XEP-0272 §Leaving is the absence of `<muji/>` in in-room
        // presence. Mirror that XMPP-native leave marker to the SFU
        // registry just like full MUC leave / unclean disconnect do,
        // otherwise a hard-refreshed tab can clear the room indicator
        // while its LiveKit participant and issued token JTIs linger.
        super::super::super::muc_call_sfu::unregister_after_muji_clear(
            state,
            room_jid,
            sender_jid,
            occupancy_session,
        )
        .await;
    }

    // XEP-0045 §7.7: a user may change their *own* in-room presence
    // only. The nick pre-check above already rejected any presence
    // addressed to a nick other than the sender's authoritative one
    // (with `<not-acceptable/>`, per §7.6), so by this point the
    // resolved nick always matches `to=room/<nick>`.
    debug!(
        room = %room_jid,
        nick = %outcome.update.sender_nick,
        active = outcome.active_muji.is_some(),
        session_mujis = outcome.session_mujis.len(),
        recipients = outcome.update.recipients.len(),
        "Broadcasting MUC Muji presence update"
    );

    // Apply the in-call presence state (#1029 raised hand / #1030 mute)
    // carried on the same stanza. Tracked independently of muji so each
    // stays single-purpose; the post-update per-session states decorate
    // the reflected presences below with the room-authoritative
    // `<in-call>` child rather than echoing the client payload (which
    // would misattribute a sibling session's hand/mute). The sender was
    // already confirmed as an occupant via the muji upsert above, so a
    // `None`/error here just means no in-call state to reflect.
    // Enforce the invariant "in-call state <-> active call participant"
    // server-side: when this stanza is the XEP-0272 leave marker
    // (`clears_muji_presence`), the occupant is no longer in the call, so
    // the hand MUST be lowered and the mute dropped regardless of any
    // `<in-call>` a buggy or hostile client left on the stanza. Only an
    // in-call presence (muji active) may carry in-call sub-states.
    let in_call_state = if clears_muji_presence {
        InCallPresenceState::default()
    } else {
        extract_in_call_presence_state(incoming)
    };
    let in_call_sessions = match actor
        .ask(UpsertInCallState {
            sender_jid: sender_jid.clone(),
            occupant: Some(occupancy_session),
            state: in_call_state,
        })
        .await
    {
        Ok(Some(in_call_outcome)) => in_call_outcome.in_call_sessions,
        // The sender was superseded (or removed) between the two fenced
        // asks: nothing derived from the first mutation may be broadcast or
        // anchored on its behalf (#1703).
        Ok(None) => return Some(Vec::new()),
        Err(_) => Vec::new(),
    };

    // A terminal commit can land immediately after the mailbox admission
    // read. The mutation then belongs to the ending incumbent, not a
    // successor; do not acknowledge it or create a fresh thread. Keep the
    // lock until returning so the pending sweep still owns that state.
    if let Some((store, call_id)) = durable_muji.as_ref() {
        if previous_call_is_ending(store, call_id).await {
            return Some(terminal_muji_refusal(room_jid, nick, sender_jid));
        }
    }

    let reflection = MarkerReflection {
        room: room_jid,
        sender: sender_jid,
        stanza: &stanza,
        outcome: &outcome,
        sender_in_call: in_call_state,
        in_call_sessions: &in_call_sessions,
    };
    // A held marker being shown finishes telling the room before its sender's
    // leave is told (`show_held_marker`).
    let leave_guard = if clears_muji_presence {
        Some(CallThreadRoomGuard::acquire(state, room_jid).await)
    } else {
        None
    };
    // Every other session is told before the call's start is announced.
    reflection.tell_others(state).await;
    drop(leave_guard);
    let responses = reflection
        .seen_by(state, sender_jid)
        .into_iter()
        .map(|presence| stanza_to_xml(&Stanza::Presence(presence)))
        .collect();

    if clears_muji_presence {
        // The durable completion retry is persisted INSIDE
        // `maybe_broadcast_call_thread_ended`'s per-room lock on a
        // retryable failure (#1612 review round 13), so this caller no
        // longer snapshots the fence post-hoc — a replacement call can
        // no longer race the capture.
        let _ = crate::server::routes::call_thread_end::maybe_broadcast_call_thread_ended(
            state, room_jid,
        )
        .await;
    }

    start_call_thread(state, room_jid, sender_jid, &outcome).await;
    Some(responses)
}

#[cfg(test)]
mod tests {
    //! XEP-conformance tests for the `<muji xmlns='urn:xmpp:jingle:muji:0'/>`
    //! presence-extension forwarding path. Per the CLAUDE.md
    //! XEP-custom-test-suite hard rule, every implemented XEP carries
    //! dedicated wire-level tests. These pin the extraction step;
    //! actor-level tests in `muc::room_actor::tests` cover the
    //! room-state side of the same boundary.
    use super::*;
    use minidom::Element;
    use waddle_xmpp::xep::xep0272::NS_MUJI;
    use xmpp_parsers::presence::{Presence as ParsedPresence, Type as PresenceType};

    fn presence_with_muji_contents() -> ParsedPresence {
        let mut presence = ParsedPresence::new(PresenceType::None);
        let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                     <content creator='initiator' name='audio'>\
                       <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/>\
                     </content>\
                   </muji>";
        let muji: Element = xml.parse().expect("muji XML parses");
        presence.payloads.push(muji);
        presence
    }

    fn presence_with_muji_preparing() -> ParsedPresence {
        let mut presence = ParsedPresence::new(PresenceType::None);
        let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'><preparing/></muji>";
        let muji: Element = xml.parse().expect("muji XML parses");
        presence.payloads.push(muji);
        presence
    }

    #[test]
    fn extract_muji_returns_typed_active_advertisement() {
        let presence = presence_with_muji_contents();
        let muji = extract_muji(&presence).expect("active <muji/> parses");
        assert!(muji.is_active());
        assert_eq!(muji.contents.len(), 1);
        assert_eq!(muji.contents[0].name.0, "audio");
    }

    #[test]
    fn extract_muji_returns_preparing_advertisement() {
        let presence = presence_with_muji_preparing();
        let muji = extract_muji(&presence).expect("preparing <muji/> parses");
        assert!(muji.preparing);
        assert!(!muji.is_active());
    }

    #[test]
    fn extract_muji_returns_none_for_missing_payload() {
        // A presence with no `<muji/>` extension. The update path may
        // use this as a clear marker, but never as a call advertisement.
        let presence = ParsedPresence::new(PresenceType::None);
        assert!(extract_muji(&presence).is_none());
    }

    #[test]
    fn is_muc_join_presence_detects_xep0045_join_payload() {
        let mut presence = ParsedPresence::new(PresenceType::None);
        presence
            .payloads
            .push(Element::builder("x", NS_MUC).build());

        assert!(is_muc_join_presence(&presence));
    }

    #[test]
    fn muji_presence_with_the_join_payload_is_an_update_not_a_plain_join() {
        let mut presence = ParsedPresence::new(PresenceType::None);
        presence
            .payloads
            .push(Element::builder("x", NS_MUC).build());
        assert!(is_plain_muc_join_presence(&presence));

        presence
            .payloads
            .push(Element::builder("muji", NS_MUJI).build());
        assert!(is_muc_join_presence(&presence));
        assert!(!is_plain_muc_join_presence(&presence));
    }

    #[test]
    fn is_muc_join_presence_ignores_plain_muji_clear_presence() {
        let presence = ParsedPresence::new(PresenceType::None);

        assert!(!is_muc_join_presence(&presence));
    }

    #[test]
    fn extract_muji_returns_none_for_wrong_namespace() {
        // An element named `muji` in a different namespace is NOT
        // the Muji extension — must be ignored.
        let mut presence = ParsedPresence::new(PresenceType::None);
        let muji = Element::builder("muji", "urn:example:other:0").build();
        presence.payloads.push(muji);
        assert!(extract_muji(&presence).is_none());
        let _ = NS_MUJI; // import sanity
    }
}
