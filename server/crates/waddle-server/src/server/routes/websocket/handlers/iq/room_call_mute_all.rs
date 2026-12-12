//! One-shot mute of a room call's current audio publications.

use std::collections::HashSet;
use std::sync::Arc;

use futures::stream;
use futures::StreamExt;
use jid::{BareJid, FullJid};
use kameo::actor::ActorRef;
use tracing::warn;
use waddle_sfu::{
    AdminCallSite, CallId, Identity, ParticipantPublications, TrackKind, TrackMuteOutcome,
};
use waddle_xmpp::commands::{CommandContext, CommandResult, Note};
use waddle_xmpp::muc::room_actor::{GetAdminContext, GetSnapshot, RoomActor};
use waddle_xmpp::muc::room_registry_actor::{CheckRoomActorClaim, GetRoom};
use waddle_xmpp::xep::xep0050::{Action, AdHocCommandCondition};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    InvalidNoticeIdentifier, NoticeCode, NoticePayload, NoticeValue, NoticeValueName,
    NoticeValueText,
};
use waddle_xmpp::XmppError;
use waddle_xmpp_core::types::{Affiliation, Role};

use super::room_commands::{RoomCommandEligibility, ROOM_COMMAND_LOOKUP_TIMEOUT};
use crate::audit_trail::HostMuteTarget;
use crate::call_binding::CallBinding;
use crate::call_binding_runtime::CallBindingManager;
use crate::call_notices::{CallNotice, CallNotices, NoticeTexts};
use crate::server::routes::websocket::WebSocketState;

pub(super) const NODE_CALL_MUTE_ALL: &str = "urn:waddle:call:mute-all:0";

const MUTE_CONCURRENCY: usize = 8;

pub(crate) async fn register_mute_all(state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(state);
    state
        .deps
        .protocol
        .command_registry
        .register(NODE_CALL_MUTE_ALL, "Mute all audio", move |ctx| {
            let state = weak_state.clone();
            async move {
                let Some(state) = state.upgrade() else {
                    return CommandResult::Error(XmppError::internal_server_error(None));
                };
                match execute(&state, ctx).await {
                    Ok(note) => CommandResult::Completed {
                        session_id: None,
                        form: None,
                        notes: vec![note],
                    },
                    Err(error) => CommandResult::Error(error),
                }
            }
        })
        .await;
}

pub(super) struct AuthorizedMute {
    room_actor: ActorRef<RoomActor>,
    binding: CallBinding,
    nick: NoticeValueText,
    moderators: HashSet<FullJid>,
}

pub(super) async fn authorize(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
) -> Result<RoomCommandEligibility<AuthorizedMute>, ()> {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    let Ok(call_id) = CallId::try_new(room.as_str()) else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    let Some(room_actor) = state
        .room_registry_of(room)
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map_err(|error| warn!(%room, ?error, "Could not load room actor for mute-all"))?
    else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    let snapshot = room_actor
        .ask(GetSnapshot)
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map_err(|error| warn!(%room, ?error, "Could not read room snapshot for mute-all"))?
        .room;
    let affiliation = snapshot.affiliation(&requester.to_bare());
    let occupant = snapshot.find_occupant_by_real_jid(requester);
    if snapshot.config.group_dm
        || affiliation == Affiliation::Outcast
        || (snapshot.is_locked() && affiliation != Affiliation::Owner)
        || (!snapshot.config.public_room && affiliation < Affiliation::Member && occupant.is_none())
    {
        return Ok(RoomCommandEligibility::Hidden);
    }
    let Some(binding) = manager
        .read_active_binding(&call_id)
        .await
        .map_err(|error| warn!(%room, %error, "Could not read call binding for mute-all"))?
        .filter(|binding| binding.termination_requested_at_ms.is_none())
    else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    let admin = room_actor
        .ask(GetAdminContext {
            sender_jid: requester.clone(),
        })
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map_err(|error| warn!(%room, ?error, "Could not read live room role for mute-all"))?;
    let Some(moderator) = occupant
        .filter(|occupant| admin.role == Role::Moderator && occupant.role == Role::Moderator)
    else {
        return Ok(RoomCommandEligibility::Forbidden);
    };
    let nick = NoticeValueText::new(moderator.nick.clone());
    let moderators: HashSet<_> = snapshot
        .occupants
        .values()
        .filter(|occupant| occupant.role == Role::Moderator)
        .flat_map(|occupant| snapshot.occupant_sessions(&occupant.nick))
        .collect();
    Ok(RoomCommandEligibility::Offered(AuthorizedMute {
        room_actor,
        binding,
        nick,
        moderators,
    }))
}

async fn execute(state: &WebSocketState, ctx: CommandContext) -> Result<Note, XmppError> {
    if ctx
        .command
        .action
        .is_some_and(|action| action != Action::Execute)
    {
        return Err(XmppError::ad_hoc_command(
            AdHocCommandCondition::BadAction,
            None,
        ));
    }
    let room = ctx
        .iq
        .to()
        .filter(|jid| jid.resource().is_none() && jid.node().is_some())
        .map(|jid| jid.to_bare())
        .ok_or_else(command_missing)?;
    let requester = ctx
        .from
        .try_into_full()
        .map_err(|_| XmppError::forbidden(None))?;
    let auth = require_moderator(state, &room, &requester).await?;
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .ok_or_else(command_missing)?;
    let projected = manager.resolve_existing(&auth.binding.call_id).await;
    match projected {
        Ok(Some(binding)) if binding.id == auth.binding.id => {}
        Ok(_) => return Err(command_missing()),
        Err(error) => {
            warn!(%room, %error, "Could not resolve bound SFU for mute-all");
            return Ok(Note::error("Could not reach the call's media server."));
        }
    }
    let participants = match manager
        .router()
        .room_publications_for_binding(
            AdminCallSite::HostControl,
            &auth.binding.call_id,
            auth.binding.id,
        )
        .await
    {
        Ok(participants) => participants,
        Err(error) => {
            warn!(%room, %error, "Could not list call publications for mute-all");
            return Ok(Note::error("Could not read the call's audio tracks."));
        }
    };

    // The provider lookup can take time. Re-read live room authority and the
    // binding before accepting the action.
    let current = require_moderator(state, &room, &requester).await?;
    if current.binding.id != auth.binding.id {
        return Err(command_missing());
    }
    let current_claim = state
        .room_registry_of(&room)
        .ask(CheckRoomActorClaim {
            room_jid: room.clone(),
            actor_id: current.room_actor.id(),
        })
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map_err(|error| {
            warn!(%room, ?error, "Could not validate room claim for mute-all");
            XmppError::internal_server_error(None)
        })?;
    if !current_claim {
        return Err(command_missing());
    }

    let targets = mute_targets(&current, participants);
    let notice =
        MutedByModerator::new(current.nick).map_err(|_| XmppError::internal_server_error(None))?;
    let committed = manager
        .record_host_mute_all(
            &current.binding,
            &Identity::from_jid(requester),
            &state.deps.occupant_id_secret,
            &targets,
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not record mute-all intent");
            XmppError::internal_server_error(None)
        })?;
    if !committed {
        return Err(command_missing());
    }

    Ok(mute_and_notify(state, manager, &room, &current.binding, &targets, &notice).await)
}

async fn require_moderator(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
) -> Result<AuthorizedMute, XmppError> {
    match authorize(state, room, requester).await {
        Ok(RoomCommandEligibility::Offered(auth)) => Ok(auth),
        Ok(RoomCommandEligibility::Forbidden) => Err(XmppError::forbidden(Some(
            "A live room moderator role is required.".to_owned(),
        ))),
        Ok(RoomCommandEligibility::Hidden) => Err(command_missing()),
        Err(()) => Err(XmppError::internal_server_error(None)),
    }
}

fn command_missing() -> XmppError {
    XmppError::item_not_found(Some("Command node not found on this service".to_owned()))
}

fn mute_targets(
    auth: &AuthorizedMute,
    participants: Vec<ParticipantPublications>,
) -> Vec<HostMuteTarget> {
    participants
        .into_iter()
        .filter(|participant| {
            participant.binding_id == Some(auth.binding.id)
                && !auth.moderators.contains(participant.identity.as_jid())
        })
        .filter_map(|participant| {
            let tracks: Vec<_> = participant
                .tracks
                .into_iter()
                .filter(|track| track.kind == TrackKind::Audio && !track.muted)
                .map(|track| track.sid)
                .collect();
            (!tracks.is_empty()).then(|| HostMuteTarget {
                identity: participant.identity.as_jid().clone(),
                tracks,
            })
        })
        .collect()
}

async fn mute_and_notify(
    state: &WebSocketState,
    manager: &CallBindingManager,
    room: &BareJid,
    binding: &CallBinding,
    targets: &[HostMuteTarget],
    notice: &MutedByModerator,
) -> Note {
    let tracks: Vec<_> = targets
        .iter()
        .flat_map(|target| {
            target
                .tracks
                .iter()
                .cloned()
                .map(move |track| (target.identity.clone(), track))
        })
        .collect();
    let mut outcomes = stream::iter(tracks)
        .map(|(jid, track)| async move {
            let outcome = manager
                .router()
                .mute_published_track_for_binding(
                    AdminCallSite::HostControl,
                    &binding.call_id,
                    binding.id,
                    &Identity::from_jid(jid.clone()),
                    &track,
                    true,
                )
                .await;
            (jid, outcome)
        })
        .buffer_unordered(MUTE_CONCURRENCY);

    let mut applied = 0;
    let mut failed = 0;
    let mut affected = HashSet::new();
    while let Some((jid, outcome)) = outcomes.next().await {
        match outcome {
            Ok(TrackMuteOutcome::Applied) => {
                applied += 1;
                affected.insert(jid);
            }
            Ok(TrackMuteOutcome::Missing) => {}
            Err(error) => {
                failed += 1;
                warn!(%room, %error, "Call track mute failed");
            }
        }
    }

    let notices = CallNotices::new(state);
    for recipient in affected {
        if let Err(error) = notices.send_personal(room, &recipient, notice).await {
            warn!(%room, %error, "Could not deliver personal mute notice");
        }
    }
    match (applied, failed) {
        (_, 0) => Note::info(format!("Muted {applied} audio tracks.")),
        (0, _) => Note::error(format!("Could not mute {failed} audio tracks.")),
        _ => Note::warn(format!(
            "Muted {applied} audio tracks. Could not mute {failed}."
        )),
    }
}

struct MutedByModerator {
    payload: NoticePayload,
    texts: NoticeTexts,
}

impl MutedByModerator {
    fn new(nick: NoticeValueText) -> Result<Self, InvalidNoticeIdentifier> {
        let texts = NoticeTexts::new(format!("{} muted your audio.", nick.as_str()));
        Ok(Self {
            payload: NoticePayload {
                code: NoticeCode::new("muted-by-moderator")?,
                values: vec![NoticeValue {
                    name: NoticeValueName::new("actor")?,
                    value: nick,
                }],
            },
            texts,
        })
    }
}

impl CallNotice for MutedByModerator {
    fn payload(&self) -> NoticePayload {
        self.payload.clone()
    }

    fn consent_bearing(&self) -> bool {
        false
    }

    fn texts(&self) -> NoticeTexts {
        self.texts.clone()
    }
}
