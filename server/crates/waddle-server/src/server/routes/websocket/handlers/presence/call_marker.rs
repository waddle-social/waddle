//! What a room tells its occupants of one session's call marker (XEP-0272
//! `<muji/>`) and in-call state, and when.
//!
//! A marker with contents says its sender is in the room's call. The room
//! shows it once the SFU has the sender there: when the marker arrives, or,
//! for a marker it held until then, when LiveKit reports the join
//! ([`show_held_marker`]). The first marker shown starts the call's thread.

use std::sync::Arc;

use jid::{BareJid, FullJid};
use tokio::task::JoinHandle;
use tracing::warn;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::muc::build_occupant_presence_update;
use waddle_xmpp::muc::room_actor::{MujiPresenceUpdateOutcome, ShowHeldMarker};
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::{Muji, NS_MUJI};
use waddle_xmpp::xep::xep0421::OccupantIdentity;
use waddle_xmpp::xep::{
    build_call_thread_anchor, build_hint_element, build_in_call_presence_state_element,
    CallThreadAnchor, CallThreadKind, CallThreadMedia, Hint, InCallPresenceState,
    NS_WADDLE_IN_CALL,
};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::mam::ThreadId;
use waddle_xmpp_core::xep0201::{build_thread_element, ThreadInfo, CLIENT_STANZA_NS};
use waddle_xmpp_core::xep0359::build_origin_id_element;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::jingle::SessionId;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::presence::Presence;

use super::super::super::get_room_actor;
use super::fan_out_room_presences;
use crate::call_teardown_outbox::CallTeardownOutboxStore;
use crate::server::routes::call_thread_end::CallThreadRoomGuard;
use crate::server::routes::websocket::interpret_loop::build_interpret_deps;
use crate::server::routes::websocket::{ActiveCallThread, WebSocketState};

#[derive(Debug, Clone, Copy)]
struct ReflectedMujiEntry<'a> {
    owner_jid: &'a FullJid,
    muji: Option<&'a Muji>,
}

fn muji_reflection_rank(muji: Option<&Muji>) -> u8 {
    match muji {
        None => 0,
        Some(muji) if muji.is_empty() => 0,
        Some(muji) if muji.is_active() => 2,
        Some(_) => 1,
    }
}

fn reflected_muji_entries<'a>(
    sender_jid: &'a FullJid,
    sender_muji: Option<&'a Muji>,
    session_mujis: &'a [(FullJid, Muji)],
) -> Vec<ReflectedMujiEntry<'a>> {
    let mut entries = vec![ReflectedMujiEntry {
        owner_jid: sender_jid,
        muji: sender_muji,
    }];
    entries.extend(
        session_mujis
            .iter()
            .filter(|(owner_jid, _)| owner_jid != sender_jid)
            .map(|(owner_jid, muji)| ReflectedMujiEntry {
                owner_jid,
                muji: Some(muji),
            }),
    );
    entries.sort_by_key(|entry| {
        (
            muji_reflection_rank(entry.muji),
            entry.owner_jid.to_string(),
        )
    });
    entries
}

/// One session's call marker and in-call state, as the room tells of them.
pub(super) struct MarkerReflection<'a> {
    pub(super) room: &'a BareJid,
    pub(super) sender: &'a FullJid,
    /// The sender's presence, with the nickname the room gives it.
    pub(super) stanza: &'a Presence,
    pub(super) outcome: &'a MujiPresenceUpdateOutcome,
    pub(super) sender_in_call: InCallPresenceState,
    /// What other occupants see of the nick's sessions.
    pub(super) in_call_sessions: &'a [(FullJid, InCallPresenceState)],
}

impl MarkerReflection<'_> {
    /// The occupant's presence as `recipient` sees it, one stanza for each
    /// of its sessions with a marker, and the sender's in any case.
    ///
    /// `build_occupant_presence_update` clones the sender's stanza, strips
    /// server-trusted payloads (`muc#user`, hats, occupant-id), then re-adds
    /// them from the room actor's authoritative table, so a malicious client
    /// cannot inject bogus `<x xmlns='muc#user'>` items. The `<muji/>` and
    /// `<in-call/>` are likewise the room's own record of each session, never
    /// the client's payload, so a sibling resource is not stamped with
    /// another session's call, hand or mute (#1029/#1030).
    pub(super) fn seen_by(&self, state: &WebSocketState, recipient: &FullJid) -> Vec<Presence> {
        let update = &self.outcome.update;
        let from = self
            .room
            .clone()
            .with_resource_str(&update.sender_nick)
            .unwrap_or_else(|_| self.sender.clone());
        let to_sender = recipient == self.sender;
        let sender_muji = self
            .outcome
            .sender_muji
            .as_ref()
            .filter(|_| to_sender || !self.outcome.held);
        reflected_muji_entries(self.sender, sender_muji, &self.outcome.session_mujis)
            .into_iter()
            .map(|entry| {
                // XEP-0045 §7.1: sessions sharing the owner bare JID
                // receive status-110 for that occupant presence. Muji
                // preparing state remains resource-owned, so reflections
                // use the exact session JID that owns each `<muji/>`.
                let owner_bare = entry.owner_jid.to_bare();
                let identity = OccupantIdentity {
                    bare_jid: &owner_bare,
                    real_jid: Some(entry.owner_jid),
                    secret: &state.deps.occupant_id_secret,
                    hats: &state.deps.app_state.server_hats,
                };
                let is_self = recipient.to_bare() == owner_bare;
                let mut presence = build_occupant_presence_update(
                    self.stanza,
                    &from,
                    recipient,
                    update.sender_affiliation,
                    update.sender_role,
                    waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                    &identity,
                );
                presence.payloads.retain(|payload| {
                    !payload.is("muji", NS_MUJI) && !payload.is("in-call", NS_WADDLE_IN_CALL)
                });
                // An entry without a marker is the sender's exact clear.
                presence
                    .payloads
                    .extend(entry.muji.map(|muji| muji.to_element()));
                let in_call = if to_sender && entry.owner_jid == self.sender {
                    self.sender_in_call
                } else {
                    self.in_call_sessions
                        .iter()
                        .find(|(session, _)| session == entry.owner_jid)
                        .map(|(_, in_call)| *in_call)
                        .unwrap_or_default()
                };
                if !in_call.is_empty() {
                    presence
                        .payloads
                        .push(build_in_call_presence_state_element(&in_call));
                }
                presence
            })
            .collect()
    }

    /// Tell every session in the room but the sender's.
    pub(super) async fn tell_others(&self, state: &WebSocketState) {
        let batches = self
            .outcome
            .update
            .recipients
            .iter()
            .filter(|recipient| *recipient != self.sender)
            .map(|recipient| {
                let seen = self.seen_by(state, recipient);
                (
                    recipient.clone(),
                    seen.into_iter().map(Stanza::Presence).collect(),
                )
            })
            .collect();
        let _ = fan_out_room_presences(state, self.room, batches, |_| {}).await;
    }
}

/// Whether the SFU has `session` in `room`'s call, for the occupancy it is
/// asked about. Never where no SFU serves the room.
pub(super) fn joined_check(
    state: &WebSocketState,
    room: &BareJid,
    session: &FullJid,
) -> impl FnOnce(OccupancySessionGeneration) -> bool + Send + 'static {
    let sfu = state.deps.protocol.sfu.clone();
    let call = CallId::try_new(room.to_string()).ok();
    let identity = Identity::from_jid(session.clone());
    move |occupant| {
        sfu.zip(call)
            .is_some_and(|(sfu, call)| sfu.has_joined(&call, &identity, occupant))
    }
}

/// Whether the room's previous call is still being cleared, or that could
/// not be read: no marker is shown then.
pub(super) async fn previous_call_is_ending(
    outbox: &CallTeardownOutboxStore,
    call: &CallId,
) -> bool {
    match outbox.terminal_muji_pending(call).await {
        Ok(pending) => pending,
        Err(error) => {
            warn!(%call, %error, "could not check terminal Muji cleanup for a call marker");
            true
        }
    }
}

/// Show `session`'s call marker to its room if the room holds it and the SFU
/// has the session in the call. The session itself saw its marker when it
/// sent it.
///
/// A task of its own: once the room shows the marker the others must be
/// told, also when the caller stops waiting.
pub(crate) fn show_held_marker(
    state: &Arc<WebSocketState>,
    room: BareJid,
    session: FullJid,
) -> JoinHandle<()> {
    let state = Arc::clone(state);
    tokio::spawn(async move { show_marker(&state, &room, &session).await })
}

async fn show_marker(state: &WebSocketState, room: &BareJid, session: &FullJid) {
    let Some(actor) = get_room_actor(state, room).await else {
        return;
    };
    let has_joined = joined_check(state, room, session);
    let fence = state
        .deps
        .app_state
        .call_binding_manager()
        .zip(CallId::try_new(room.to_string()).ok())
        .and_then(|(manager, call)| Some((manager.binding_outbox(&call)?, call)));
    // Held until the room is told and the call's thread is registered: a
    // leave, or a sweep that ends the call, is told after that.
    let _thread_guard = CallThreadRoomGuard::acquire(state, room).await;
    let shown = actor
        .ask(ShowHeldMarker {
            session: session.clone(),
            authorize: Box::new(move |occupant| {
                Box::pin(async move {
                    if let Some((outbox, call)) = fence {
                        if previous_call_is_ending(&outbox, &call).await {
                            return false;
                        }
                    }
                    has_joined(occupant)
                })
            }),
        })
        // No timeout: a marker shown after one would reach nobody.
        .await;
    let shown = match shown {
        Ok(Some(shown)) => shown,
        Ok(None) => return,
        Err(error) => {
            warn!(%room, ?error, "could not show a held call marker; reconciliation retries");
            return;
        }
    };
    MarkerReflection {
        room,
        sender: session,
        stanza: &shown.stanza,
        outcome: &shown.update,
        sender_in_call: InCallPresenceState::default(),
        in_call_sessions: &shown.in_call_sessions,
    }
    .tell_others(state)
    .await;
    start_call_thread(state, room, session, &shown.update).await;
}

/// Post "X started a call" and open its thread, when `outcome` showed the
/// room the call's first marker. The caller holds the room's
/// [`CallThreadRoomGuard`].
///
/// Gated on the room's tenant offering calls: the thread's end
/// (`maybe_broadcast_call_thread_ended`) needs an SFU, and a thread that can
/// never end leaves a false Join affordance (#918).
pub(super) async fn start_call_thread(
    state: &WebSocketState,
    room: &BareJid,
    initiator: &FullJid,
    outcome: &MujiPresenceUpdateOutcome,
) {
    let serves_calls = state
        .tenant_for_domain(room.domain().as_str())
        .is_some_and(|tenant| state.serves_calls(tenant.domain()));
    // The first caller can leave before LiveKit has the second: the call and
    // its thread go on.
    let goes_on = outcome.continues_call && state.deps.protocol.call_threads.contains_key(room);
    if !outcome.active_call_started || goes_on || !serves_calls {
        return;
    }
    let Some(anchor) = build_call_thread_anchor_message(
        room,
        &initiator.to_bare(),
        outcome.active_muji.as_ref(),
        &outcome.update.sender_nick,
    ) else {
        return;
    };
    let deps = build_interpret_deps(state, None);
    let _ = crate::server::routes::interpret::broadcast_room_system_message(
        &deps,
        room.clone(),
        Box::new(anchor.message),
    )
    .await;
    state
        .deps
        .protocol
        .call_threads
        .insert(room.clone(), anchor.thread);
}

/// A freshly-built call-thread anchor system message together with the
/// thread it opens, which correlates the later `<call-thread-ended/>`
/// fastening back to the inbox/threads rows for this exact thread.
struct CallThreadAnchorMessage {
    message: Message,
    thread: ActiveCallThread,
}

/// Build the call-thread anchor system message. Returns `None` only in
/// the impossible case that a freshly generated UUID is empty — handled
/// without panicking so the no-`expect` hard rule holds; the caller then
/// simply skips anchoring this call.
fn build_call_thread_anchor_message(
    room_jid: &BareJid,
    initiator: &BareJid,
    active_muji: Option<&Muji>,
    initiator_nick: &str,
) -> Option<CallThreadAnchorMessage> {
    let thread_id = ThreadId::try_new(uuid::Uuid::new_v4().to_string())?;
    let anchor_origin_id = uuid::Uuid::new_v4().to_string();
    let marker = CallThreadAnchor {
        kind: CallThreadKind::Muc,
        sid: SessionId(uuid::Uuid::new_v4().to_string()),
        media: media_from_muji(active_muji),
        initiator: initiator.clone(),
        started: chrono::Utc::now(),
    };
    let body = format!("{initiator_nick} started a call");
    let mut message = Message::new(Some(jid::Jid::from(room_jid.clone())));
    message.from = Some(jid::Jid::from(room_jid.clone()));
    message.type_ = MessageType::Groupchat;
    message.bodies.insert(Lang(String::new()), body);
    message.payloads.push(build_thread_element(
        &ThreadInfo::root(thread_id.clone()),
        CLIENT_STANZA_NS,
    ));
    message
        .payloads
        .push(build_origin_id_element(&anchor_origin_id));
    message.payloads.push(build_call_thread_anchor(&marker));
    message.payloads.push(build_hint_element(Hint::Store));
    Some(CallThreadAnchorMessage {
        message,
        thread: ActiveCallThread {
            anchor_origin_id,
            initiator: marker.initiator,
            media: marker.media,
            started: marker.started,
            thread_id: thread_id.as_str().to_owned(),
        },
    })
}

fn media_from_muji(active_muji: Option<&Muji>) -> CallThreadMedia {
    let mut media = CallThreadMedia {
        audio: false,
        video: false,
    };
    if let Some(muji) = active_muji {
        for content in &muji.contents {
            match content.media {
                MediaKind::Audio => media.audio = true,
                MediaKind::Video => media.video = true,
            }
        }
    }
    if !media.audio && !media.video {
        media.audio = true;
    }
    media
}

#[cfg(test)]
mod tests {
    use super::*;
    use minidom::Element;

    fn audio() -> Muji {
        let element: Element = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
             <content creator='initiator' name='audio'>\
               <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='audio'/>\
             </content>\
           </muji>"
            .parse()
            .expect("muji XML parses");
        Muji::try_from(&element).expect("typed audio Muji parses")
    }

    #[test]
    fn media_from_muji_uses_typed_rtp_media_not_content_name() {
        let xml = "<muji xmlns='urn:xmpp:jingle:muji:0'>\
                     <content creator='initiator' name='0'>\
                       <description xmlns='urn:xmpp:jingle:apps:rtp:1' media='video'/>\
                     </content>\
                   </muji>";
        let element: Element = xml.parse().expect("muji XML parses");
        let muji = Muji::try_from(&element).expect("typed video Muji parses");
        let media = media_from_muji(Some(&muji));

        assert!(!media.audio);
        assert!(media.video);
    }

    #[test]
    fn reflected_muji_entries_preserve_sibling_preparing_after_sender_clear() {
        let sender: FullJid = "alice@example.com/mobile".parse().expect("sender");
        let sibling: FullJid = "alice@example.com/desktop".parse().expect("sibling");
        let session_mujis = vec![(sibling.clone(), Muji::preparing())];
        let entries = reflected_muji_entries(&sender, None, &session_mujis);

        assert_eq!(entries.len(), 2);
        assert!(
            entries[0].owner_jid == &sender && entries[0].muji.is_none(),
            "the sender's exact clear is emitted first"
        );
        assert!(
            entries[1].owner_jid == &sibling
                && entries[1]
                    .muji
                    .is_some_and(|muji| muji.preparing && !muji.is_active()),
            "remaining sibling preparing state is preserved with its exact owner"
        );
    }

    #[test]
    fn reflected_muji_entries_preserve_sender_and_sibling_state() {
        let sender: FullJid = "alice@example.com/mobile".parse().expect("sender");
        let sibling: FullJid = "alice@example.com/desktop".parse().expect("sibling");
        let preparing = Muji::preparing();
        let active = audio();
        let session_mujis = vec![(sender.clone(), preparing.clone()), (sibling, active)];
        let entries = reflected_muji_entries(&sender, Some(&preparing), &session_mujis);

        assert_eq!(entries.len(), 2);
        assert!(entries[0].muji.is_some_and(|muji| muji.preparing));
        assert!(entries[1].muji.is_some_and(Muji::is_active));
    }

    #[test]
    fn reflected_muji_entries_emit_active_state_last_for_legacy_clients() {
        let sender: FullJid = "alice@example.com/web".parse().expect("sender");
        let sibling: FullJid = "alice@example.com/zphone".parse().expect("sibling");
        let active = audio();
        let preparing = Muji::preparing();
        let session_mujis = vec![(sender.clone(), active.clone()), (sibling, preparing)];
        let entries = reflected_muji_entries(&sender, Some(&active), &session_mujis);

        assert_eq!(entries.len(), 2);
        assert!(
            entries.last().is_some_and(|entry| entry.muji.is_some_and(Muji::is_active)),
            "the final same-nick stanza must carry active Muji so non-occupant-id clients do not settle on preparing"
        );
    }
}
