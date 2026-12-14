//! Single-stage XEP-0050 host controls for live room calls.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::stream;
use futures::StreamExt;
use jid::{BareJid, FullJid};
use kameo::actor::ActorRef;
use tracing::warn;
use waddle_sfu::{
    AdminCallSite, CallBindingId, CallId, Identity, ParticipantPublications, TrackMuteOutcome,
    TrackSid,
};
use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_MUTE_ALL, NS_CALL_UNLOCK};
use waddle_xmpp::commands::{CommandContext, CommandResult, Note};
use waddle_xmpp::muc::room_actor::{GetSnapshot, RoomActor};
use waddle_xmpp::muc::room_registry_actor::{CheckRoomActorClaim, GetRoom};
use waddle_xmpp::muc::MucRoom;
use waddle_xmpp::xep::xep0050::{Action, AdHocCommandCondition};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    NoticeCode, NoticePayload, NoticeValue, NoticeValueName, NoticeValueText,
};
use waddle_xmpp::XmppError;
use waddle_xmpp_core::types::{Affiliation, Role};

use super::event_planning_access::is_private_event_room;
use super::room_commands::{
    check_room_command_gate, RoomCommandEligibility, RoomCommandError, ROOM_COMMAND_LOOKUP_TIMEOUT,
};
use crate::call_binding::CallBinding;
use crate::call_binding_runtime::CallBindingManager;
use crate::call_notices::{CallNotice, CallNotices, NoticeTexts};
use crate::server::routes::websocket::WebSocketState;

const MUTE_CONCURRENCY: usize = 8;

pub(crate) async fn register_room_host_controls(state: &Arc<WebSocketState>) {
    super::room_call_remove::register(state).await;
    for (node, name) in [
        (NS_CALL_MUTE_ALL, "Mute all audio"),
        (NS_CALL_LOCK, "Lock call"),
        (NS_CALL_UNLOCK, "Unlock call"),
    ] {
        let weak_state = Arc::downgrade(state);
        state
            .deps
            .protocol
            .command_registry
            .register(node, name, move |ctx| {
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
}

pub(super) struct AuthorizedHost {
    pub(super) participants: HashMap<BareJid, String>,
    room_actor: ActorRef<RoomActor>,
    pub(super) binding: CallBinding,
    pub(super) nick: NoticeValueText,
    moderators: HashSet<FullJid>,
}

pub(super) async fn authorize(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
    expected_binding: Option<CallBindingId>,
) -> Result<RoomCommandEligibility<AuthorizedHost>, RoomCommandError> {
    check_room_command_gate(state, room).await?;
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
        .map_err(|error| {
            warn!(%room, ?error, "Could not load room actor for mute-all");
            RoomCommandError::RoomLookup
        })?
    else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    // Check room visibility before consulting its call binding.
    if !room_visible(&room_snapshot(&room_actor, room).await?, room, requester) {
        return Ok(RoomCommandEligibility::Hidden);
    }
    let Some(binding) = manager
        .read_active_binding(&call_id)
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not read call binding for mute-all");
            RoomCommandError::BindingLookup
        })?
        .filter(|binding| {
            binding.termination_requested_at_ms.is_none()
                && expected_binding.is_none_or(|expected| binding.id == expected)
        })
    else {
        return Ok(RoomCommandEligibility::Hidden);
    };

    // Use the same live roster for authorizing the host and exempting moderators.
    let snapshot = room_snapshot(&room_actor, room).await?;
    if !room_visible(&snapshot, room, requester) {
        return Ok(RoomCommandEligibility::Hidden);
    }
    let Some(moderator) = snapshot
        .find_occupant_by_real_jid(requester)
        .filter(|occupant| occupant.role == Role::Moderator)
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
    let mut participants: HashMap<_, _> = snapshot
        .occupants
        .values()
        .filter(|occupant| occupant.role != Role::Moderator)
        .map(|occupant| (occupant.real_jid.to_bare(), occupant.nick.clone()))
        .collect();
    // Removal affects the entire account. A second nick with a lesser
    // role must not make any moderator's devices eligible for removal.
    for moderator in &moderators {
        participants.remove(&moderator.to_bare());
    }
    Ok(RoomCommandEligibility::Offered(AuthorizedHost {
        participants,
        room_actor,
        binding,
        nick,
        moderators,
    }))
}

async fn room_snapshot(
    actor: &ActorRef<RoomActor>,
    room: &BareJid,
) -> Result<MucRoom, RoomCommandError> {
    actor
        .ask(GetSnapshot)
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map(|snapshot| snapshot.room)
        .map_err(|error| {
            warn!(%room, ?error, "Could not read room snapshot for mute-all");
            RoomCommandError::RoomLookup
        })
}

fn room_visible(snapshot: &MucRoom, room: &BareJid, requester: &FullJid) -> bool {
    let affiliation = snapshot.affiliation(&requester.to_bare());
    if snapshot.config.group_dm
        || affiliation == Affiliation::Outcast
        || (snapshot.is_locked() && affiliation != Affiliation::Owner)
    {
        return false;
    }
    if affiliation >= Affiliation::Member {
        return true;
    }
    if is_private_event_room(room) || snapshot.config.members_only {
        return false;
    }
    (snapshot.config.public_room && !snapshot.config.password_protected())
        || snapshot.find_occupant_by_real_jid(requester).is_some()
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
    let auth = require_moderator(state, &room, &requester, None).await?;
    let manager = state
        .deps
        .app_state
        .call_binding_manager()
        .ok_or_else(command_missing)?;
    if matches!(ctx.command.node.as_str(), NS_CALL_LOCK | NS_CALL_UNLOCK) {
        if ctx.command.form.is_some() {
            return Err(XmppError::ad_hoc_command(
                AdHocCommandCondition::BadPayload,
                None,
            ));
        }
        let locked = ctx.command.node == NS_CALL_LOCK;
        let current = recheck_moderator(state, &room, &requester, auth.binding.id).await?;
        let changed = manager
            .record_host_lock(
                &current.binding,
                &Identity::from_jid(requester),
                &state.deps.occupant_id_secret,
                locked,
            )
            .await
            .map_err(|error| {
                warn!(%room, %error, "Could not commit call lock");
                XmppError::internal_server_error(None)
            })?;
        if !changed {
            return Err(command_missing());
        }
        return Ok(Note::info(if locked {
            "Call locked."
        } else {
            "Call unlocked."
        }));
    }
    let projected = manager.resolve_existing(&auth.binding.call_id).await;
    match projected {
        Ok(Some(binding)) if binding.id == auth.binding.id => {}
        Ok(_) => return Err(command_missing()),
        Err(error) => {
            warn!(%room, %error, "Could not resolve bound SFU for mute-all");
            return Err(XmppError::service_unavailable(Some(
                "Could not reach the call's media server.".to_owned(),
            )));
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
            return Err(XmppError::service_unavailable(Some(
                "Could not read the call's audio tracks.".to_owned(),
            )));
        }
    };

    // The provider lookup can take time. Re-read live room authority and the
    // binding before accepting the action.
    let current = recheck_moderator(state, &room, &requester, auth.binding.id).await?;
    let targets = mute_targets(&current, participants);
    let notice = ModeratorNotice::new(current.nick);
    let committed = manager
        .record_host_mute_all(
            &current.binding,
            &Identity::from_jid(requester),
            &state.deps.occupant_id_secret,
            targets
                .iter()
                .map(|target| (&target.identity, target.tracks.as_slice())),
        )
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not record mute-all intent");
            XmppError::internal_server_error(None)
        })?;
    if !committed {
        return Err(command_missing());
    }

    mute_and_notify(state, manager, &room, &current.binding, targets, &notice).await
}

pub(super) async fn recheck_moderator(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
    binding: CallBindingId,
) -> Result<AuthorizedHost, XmppError> {
    let current = require_moderator(state, room, requester, Some(binding)).await?;
    let current_claim = state
        .room_registry_of(room)
        .ask(CheckRoomActorClaim {
            room_jid: room.clone(),
            actor_id: current.room_actor.id(),
        })
        .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
        .await
        .map_err(|error| {
            warn!(%room, ?error, "Could not validate room claim for host control");
            XmppError::internal_server_error(None)
        })?;
    if !current_claim {
        return Err(command_missing());
    }

    Ok(current)
}

pub(super) async fn require_moderator(
    state: &WebSocketState,
    room: &BareJid,
    requester: &FullJid,
    expected_binding: Option<CallBindingId>,
) -> Result<AuthorizedHost, XmppError> {
    authorize(state, room, requester, expected_binding)
        .await
        .and_then(RoomCommandEligibility::require_offered)
        .map_err(RoomCommandError::execute_error)
}

fn command_missing() -> XmppError {
    RoomCommandError::Hidden.execute_error()
}

struct MuteTarget {
    identity: Identity,
    tracks: Vec<TrackSid>,
}

fn mute_targets(
    auth: &AuthorizedHost,
    participants: Vec<ParticipantPublications>,
) -> Vec<MuteTarget> {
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
                .filter(|track| track.is_voice() && !track.muted)
                .map(|track| track.sid)
                .collect();
            (!tracks.is_empty()).then_some(MuteTarget {
                identity: participant.identity,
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
    targets: Vec<MuteTarget>,
    notice: &ModeratorNotice,
) -> Result<Note, XmppError> {
    let tracks = targets.into_iter().flat_map(|target| {
        target
            .tracks
            .into_iter()
            .map(move |track| (target.identity.clone(), track))
    });
    let mut outcomes = stream::iter(tracks)
        .map(|(identity, track)| async move {
            let outcome = manager
                .router()
                .mute_published_track_for_binding(
                    AdminCallSite::HostControl,
                    &binding.call_id,
                    binding.id,
                    &identity,
                    &track,
                )
                .await;
            (identity.as_jid().clone(), outcome)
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
        (_, 0) => Ok(Note::info(format!("Muted {applied} audio tracks."))),
        (0, _) => Err(XmppError::internal_server_error(Some(format!(
            "Could not mute {failed} audio tracks."
        )))),
        _ => Ok(Note::warn(format!(
            "Muted {applied} audio tracks. Could not mute {failed}."
        ))),
    }
}

pub(super) struct ModeratorNotice {
    payload: NoticePayload,
    texts: NoticeTexts,
}

impl ModeratorNotice {
    fn new(nick: NoticeValueText) -> Self {
        let text = format!("{} muted your audio.", nick.as_str());
        Self::personal(NoticeCode::muted_by_moderator(), nick, text)
    }

    pub(super) fn personal(code: NoticeCode, nick: NoticeValueText, text: String) -> Self {
        let texts = NoticeTexts::new(text);
        Self {
            payload: NoticePayload {
                code,
                values: vec![NoticeValue {
                    name: NoticeValueName::actor(),
                    value: nick,
                }],
            },
            texts,
        }
    }
}

impl CallNotice for ModeratorNotice {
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
