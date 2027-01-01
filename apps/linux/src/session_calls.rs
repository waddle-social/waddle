//! The session's call verbs: thin calls into the shared protocol facade
//! (XEP-0353 invitations, XEP-0166 sessions, XEP-0215 ICE services), and
//! the translation of its call events into `crate::call`'s types.

use std::future::Future;
use std::sync::Arc;

use jid::{BareJid, Jid};
use waddle_xmpp_client_ffi::{
    WaddleAccountServices, WaddleCallEvent, WaddleCallEventKind, WaddleCallMedia,
    WaddleCallSessionTerminateOutcome, WaddleError, WaddleExternalService,
    WaddleExternalServiceTransport, WaddleExternalServiceType, WaddleJingleReason,
    WaddleLiveKitJoin, WaddleMessage,
};

use crate::call::{CallEvent, CallEventKind, CallJoin, CallMedia, JingleReason};
use crate::call_engine::Wire;
use crate::call_media::{IceKind, IceService, IceTransport};
use crate::call_screen::JOIN_REFUSED;
use crate::runtime;
use crate::session::Session;

/// How the server answered a session-terminate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminated {
    Ok,
    /// The server no longer knows the session (a crashed peer, a recovered
    /// session); the `<finish/>` bookend still goes out.
    Orphaned,
    Error,
}

fn media_from(media: WaddleCallMedia) -> CallMedia {
    CallMedia {
        audio: media.audio,
        video: media.video,
    }
}

fn join_from(join: WaddleLiveKitJoin) -> CallJoin {
    CallJoin {
        url: join.url,
        room: join.room,
        identity: join.identity,
        token: join.token,
    }
}

fn reason_from(reason: WaddleJingleReason) -> JingleReason {
    match reason {
        WaddleJingleReason::AlternativeSession => JingleReason::AlternativeSession,
        WaddleJingleReason::Busy => JingleReason::Busy,
        WaddleJingleReason::Cancel => JingleReason::Cancel,
        WaddleJingleReason::ConnectivityError => JingleReason::ConnectivityError,
        WaddleJingleReason::Decline => JingleReason::Decline,
        WaddleJingleReason::Expired => JingleReason::Expired,
        WaddleJingleReason::FailedApplication => JingleReason::FailedApplication,
        WaddleJingleReason::FailedTransport => JingleReason::FailedTransport,
        WaddleJingleReason::GeneralError => JingleReason::GeneralError,
        WaddleJingleReason::Gone => JingleReason::Gone,
        WaddleJingleReason::IncompatibleParameters => JingleReason::IncompatibleParameters,
        WaddleJingleReason::MediaError => JingleReason::MediaError,
        WaddleJingleReason::SecurityError => JingleReason::SecurityError,
        WaddleJingleReason::Success => JingleReason::Success,
        WaddleJingleReason::Timeout => JingleReason::Timeout,
        WaddleJingleReason::UnsupportedApplications => JingleReason::UnsupportedApplications,
        WaddleJingleReason::UnsupportedTransports => JingleReason::UnsupportedTransports,
    }
}

fn reason_to(reason: JingleReason) -> WaddleJingleReason {
    match reason {
        JingleReason::AlternativeSession => WaddleJingleReason::AlternativeSession,
        JingleReason::Busy => WaddleJingleReason::Busy,
        JingleReason::Cancel => WaddleJingleReason::Cancel,
        JingleReason::ConnectivityError => WaddleJingleReason::ConnectivityError,
        JingleReason::Decline => WaddleJingleReason::Decline,
        JingleReason::Expired => WaddleJingleReason::Expired,
        JingleReason::FailedApplication => WaddleJingleReason::FailedApplication,
        JingleReason::FailedTransport => WaddleJingleReason::FailedTransport,
        JingleReason::GeneralError => WaddleJingleReason::GeneralError,
        JingleReason::Gone => WaddleJingleReason::Gone,
        JingleReason::IncompatibleParameters => WaddleJingleReason::IncompatibleParameters,
        JingleReason::MediaError => WaddleJingleReason::MediaError,
        JingleReason::SecurityError => WaddleJingleReason::SecurityError,
        JingleReason::Success => WaddleJingleReason::Success,
        JingleReason::Timeout => WaddleJingleReason::Timeout,
        JingleReason::UnsupportedApplications => WaddleJingleReason::UnsupportedApplications,
        JingleReason::UnsupportedTransports => WaddleJingleReason::UnsupportedTransports,
    }
}

/// Live notices have a readable body for this exact device. Linux has no
/// room-call slot, so a personal removal can only be presented as a notice
/// from a joined room. It never changes membership or the 1:1 call slot.
pub fn personal_notice<'a>(
    message: &'a WaddleMessage,
    own: &Jid,
    active_room: Option<&str>,
    joined: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    let notice = message.call_notice.as_ref()?;
    if message.message_type != "normal"
        || message.timestamp.is_some()
        || message.carbon.is_some()
        || own.resource().is_none()
        || message.to.as_deref()?.parse::<Jid>().ok()? != *own
    {
        return None;
    }
    let from = message.from.as_deref()?.parse::<BareJid>().ok()?;
    let trusted = match notice.code.as_str() {
        "removed-by-moderator" | "muted-by-moderator" => {
            from.node().is_some()
                && notice.initiator.is_none()
                && notice.sid.is_none()
                && joined(from.as_str())
        }
        "call-ended-by-owner" | "call-ended-by-operator" => {
            // For 1:1 calls, the server scopes the SFU room to initiator::sid.
            let (initiator, sid) = active_room?.split_once("::")?;
            let caller = notice.initiator.as_ref()?;
            from.node().is_none()
                && from.domain() == caller.domain()
                && caller.as_str() == initiator
                && notice.sid.as_ref().map(|id| id.as_str()) == Some(sid)
        }
        _ => false,
    };
    message
        .body
        .as_deref()
        .filter(|body| trusted && !body.trim().is_empty())
}

/// A call event from the facade. A malformed sender address never crosses
/// into the single-slot engine: call routing needs a valid sender.
pub fn call_event_from(event: WaddleCallEvent) -> Option<CallEvent> {
    let Ok(from) = event.from.parse::<Jid>() else {
        tracing::debug!("dropped call event: invalid sender JID");
        return None;
    };
    let kind = match event.kind {
        WaddleCallEventKind::Propose { media } => CallEventKind::Propose(media_from(media)),
        WaddleCallEventKind::Ringing => CallEventKind::Ringing,
        WaddleCallEventKind::Proceed => CallEventKind::Proceed,
        WaddleCallEventKind::Reject { reason, tie_break } => CallEventKind::Reject {
            reason: reason.map(reason_from),
            tie_break,
        },
        WaddleCallEventKind::Retract { reason, tie_break } => CallEventKind::Retract {
            reason: reason.map(reason_from),
            tie_break,
        },
        WaddleCallEventKind::Finish { reason, .. } => CallEventKind::Finish {
            reason: reason.map(reason_from),
        },
        WaddleCallEventKind::SessionInitiate { join, media } => CallEventKind::SessionInitiate {
            join: join_from(join),
            media: media_from(media),
        },
        WaddleCallEventKind::SessionAccept { join, media } => CallEventKind::SessionAccept {
            join: join_from(join),
            media: media_from(media),
        },
        WaddleCallEventKind::SessionTerminate { reason } => CallEventKind::SessionTerminate {
            reason: reason.map(reason_from),
        },
    };
    Some(CallEvent {
        from,
        sid: event.sid,
        kind,
    })
}

fn ice_service_from(service: WaddleExternalService) -> IceService {
    IceService {
        kind: match service.service_type {
            WaddleExternalServiceType::Stun => IceKind::Stun,
            WaddleExternalServiceType::Turn => IceKind::Turn,
            WaddleExternalServiceType::Turns => IceKind::Turns,
        },
        host: service.host,
        port: service.port,
        transport: service.transport.map(|transport| match transport {
            WaddleExternalServiceTransport::Udp => IceTransport::Udp,
            WaddleExternalServiceTransport::Tcp => IceTransport::Tcp,
        }),
        username: service.username,
        password: service.password,
    }
}

async fn fetch_call_ice_services<F>(
    account: Option<WaddleAccountServices>,
    fetch: impl FnOnce(String) -> F,
) -> Result<Vec<IceService>, String>
where
    F: Future<Output = Result<Vec<WaddleExternalService>, WaddleError>>,
{
    let Some(mixer) = account.and_then(|services| services.calls) else {
        return Ok(Vec::new());
    };
    call_ice_services(fetch(mixer).await)
}

fn call_ice_services(
    result: Result<Vec<WaddleExternalService>, WaddleError>,
) -> Result<Vec<IceService>, String> {
    match result {
        Ok(services) => Ok(services.into_iter().map(ice_service_from).collect()),
        Err(WaddleError::Stanza { condition, text }) if condition == "forbidden" => Err(text
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| JOIN_REFUSED.into())),
        Err(error) => {
            tracing::debug!(?error, "external services lookup failed");
            Ok(Vec::new())
        }
    }
}

impl Session {
    /// This device's bound address: the initiator of calls it places and
    /// the responder of calls it answers.
    pub fn own_full_jid(&self) -> Option<Jid> {
        format!("{}/{}", self.me.bare, self.resource).parse().ok()
    }

    /// Send one call stanza. True when it went out.
    pub async fn send_call(&self, wire: Wire) -> bool {
        let client = Arc::clone(&self.client);
        runtime::spawn(async move {
            match wire {
                Wire::Propose { to, sid, media } => {
                    client
                        .send_call_propose(to.to_string(), sid, media.audio, media.video)
                        .await
                }
                Wire::Ringing { to, sid } => client.send_call_ringing(to.to_string(), sid).await,
                Wire::Proceed { to, sid } => client.send_call_proceed(to.to_string(), sid).await,
                Wire::Reject {
                    to,
                    sid,
                    tie_break: false,
                } => client.send_call_reject(to.to_string(), sid).await,
                Wire::Reject {
                    to,
                    sid,
                    tie_break: true,
                } => client.send_call_reject_tie_break(to.to_string(), sid).await,
                Wire::Retract { to, sid } => client.send_call_retract(to.to_string(), sid).await,
                Wire::RetractTieBreak { to, sid } => {
                    client
                        .send_call_retract_tie_break(to.to_string(), sid)
                        .await
                }
                Wire::Finish {
                    to,
                    sid,
                    reason: None,
                } => client.send_call_finish(to.to_string(), sid).await,
                Wire::Finish {
                    to,
                    sid,
                    reason: Some(reason),
                } => {
                    client
                        .send_call_finish_with_reason(to.to_string(), sid, reason_to(reason))
                        .await
                }
                Wire::SessionInitiate {
                    to,
                    initiator,
                    sid,
                    media,
                } => {
                    client
                        .send_call_session_initiate(
                            to.to_string(),
                            initiator.to_string(),
                            sid,
                            media.audio,
                            media.video,
                        )
                        .await
                }
                Wire::SessionAccept {
                    to,
                    responder,
                    sid,
                    media,
                } => {
                    client
                        .send_call_session_accept(
                            to.to_string(),
                            responder.to_string(),
                            sid,
                            media.audio,
                            media.video,
                        )
                        .await
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    /// End the Jingle session at `peer`.
    pub async fn terminate_call(&self, peer: Jid, sid: String, reason: JingleReason) -> Terminated {
        let client = Arc::clone(&self.client);
        let outcome = runtime::spawn(async move {
            client
                .send_call_session_terminate_with_outcome(
                    peer.to_string(),
                    sid,
                    Some(reason_to(reason)),
                )
                .await
        })
        .await;
        match outcome {
            Ok(WaddleCallSessionTerminateOutcome::Ok) => Terminated::Ok,
            Ok(WaddleCallSessionTerminateOutcome::Orphaned) => Terminated::Orphaned,
            Ok(WaddleCallSessionTerminateOutcome::Error) | Err(_) => Terminated::Error,
        }
    }

    /// Whether `peer` receives our presence (RFC 6121 subscription `from`
    /// or `both`). XEP-0353 answers a proposal with `<ringing/>` only for
    /// such a contact: replying to a stranger leaks that we are online.
    pub async fn peer_receives_our_presence(&self, peer: BareJid) -> bool {
        let client = Arc::clone(&self.client);
        let contacts = runtime::spawn(async move { client.fetch_roster_contacts().await }).await;
        match contacts {
            Ok(Ok(contacts)) => contacts.iter().any(|contact| {
                contact.receives_our_presence
                    && contact
                        .jid
                        .parse::<Jid>()
                        .is_ok_and(|jid| jid.to_bare() == peer)
            }),
            Ok(Err(error)) => {
                tracing::debug!(?error, "roster lookup for the call gate failed");
                false
            }
            Err(_) => false,
        }
    }

    /// Get the account mixer's STUN and TURN services for this admitted 1:1 call.
    /// If discovery fails, LiveKit supplies its own servers. A refusal ends the call.
    pub async fn ice_services(&self) -> Result<Vec<IceService>, String> {
        let client = Arc::clone(&self.client);
        runtime::spawn(async move {
            let account = client.account_services().await.ok();
            fetch_call_ice_services(account, |mixer| client.fetch_external_services(mixer)).await
        })
        .await
        .unwrap_or_else(|_| Ok(Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relay_lookup_uses_the_account_call_service_for_each_call() {
        let mut requests = Vec::new();
        let account = WaddleAccountServices {
            muc: "rooms.example.org".into(),
            spaces: "spaces.example.org".into(),
            push: None,
            community: None,
            calls: Some("relay.example.net".into()),
            discovered_muc: None,
            discovered_spaces: None,
            components: vec![],
        };
        for _ in 0..2 {
            fetch_call_ice_services(Some(account.clone()), |mixer| {
                requests.push(mixer);
                std::future::ready(Ok(Vec::new()))
            })
            .await
            .expect("relay lookup");
        }
        assert_eq!(requests, ["relay.example.net", "relay.example.net"]);
    }

    #[tokio::test]
    async fn relay_lookup_without_a_call_service_allows_livekit_defaults() {
        let mut requested = false;
        let services = fetch_call_ice_services(None, |_| {
            requested = true;
            std::future::ready(Ok(Vec::new()))
        })
        .await
        .expect("call can proceed");
        assert!(!requested);
        assert!(services.is_empty());
    }

    #[test]
    fn relay_refusal_preserves_the_mixers_text() {
        let error = WaddleError::Stanza {
            condition: "forbidden".into(),
            text: Some("The host closed the call.".into()),
        };
        assert_eq!(
            call_ice_services(Err(error)).expect_err("forbidden"),
            "The host closed the call."
        );
    }

    #[test]
    fn relay_refusal_without_text_uses_the_call_message() {
        let error = WaddleError::Stanza {
            condition: "forbidden".into(),
            text: None,
        };
        assert_eq!(
            call_ice_services(Err(error)).expect_err("forbidden"),
            "You can’t join this call."
        );
    }

    #[test]
    fn relay_failures_other_than_forbidden_allow_livekit_defaults() {
        for error in [
            WaddleError::Timeout,
            WaddleError::Transport,
            WaddleError::Stanza {
                condition: "service-unavailable".into(),
                text: Some("The relay is offline.".into()),
            },
        ] {
            assert!(call_ice_services(Err(error))
                .expect("call can proceed")
                .is_empty());
        }
    }

    #[test]
    fn room_removal_notice_is_personal_live_and_from_a_joined_room() {
        let own: Jid = "david@waddle.social/linux".parse().expect("device");
        let room = "general@muc.waddle.social";
        let mut message = crate::session::tests::wire(room, "normal", "Ana removed you.");
        message.timestamp = None;
        message.call_notice = Some(waddle_xmpp_client_ffi::WaddleCallNotice {
            code: waddle_xmpp_core::waddle_call_notice::NoticeCode::new("removed-by-moderator")
                .expect("notice code"),
            actor: Some("Ana".into()),
            initiator: None,
            sid: None,
            account: None,
        });
        let read = |msg: &waddle_xmpp_client_ffi::WaddleMessage| {
            personal_notice(msg, &own, None, |jid| jid == room).map(str::to_owned)
        };
        assert_eq!(read(&message).as_deref(), Some("Ana removed you."));
        assert!(personal_notice(&message, &own, None, |_| false).is_none());
        let mut ordinary = message.clone();
        ordinary.from = Some("ana@example.org".into());
        assert!(
            read(&ordinary).is_none(),
            "a normal peer message is not a service notice"
        );
        message.from = Some(format!("{room}/Ana"));
        assert!(read(&message).is_none());
        message.from = Some(room.into());
        message.to = Some("david@waddle.social/phone".into());
        assert!(read(&message).is_none());
        message.to = Some(own.to_string());
        message.timestamp = Some("2026-10-18T12:00:00Z".into());
        assert!(read(&message).is_none());
    }

    #[test]
    fn administrative_notice_matches_the_initiators_service_and_bound_direct_call() {
        let own: Jid = "david@waddle.social/linux".parse().expect("device");
        let mut message =
            crate::session::tests::wire("example.org", "normal", "The owner ended this call.");
        message.timestamp = None;
        message.call_notice = Some(waddle_xmpp_client_ffi::WaddleCallNotice {
            code: waddle_xmpp_core::waddle_call_notice::NoticeCode::call_ended_by_owner(),
            actor: None,
            initiator: Some("ana@example.org".parse().expect("initiator")),
            sid: Some(waddle_xmpp_client_ffi::InCallSessionId::try_new("c9").expect("sid")),
            account: None,
        });
        let active = Some("ana@example.org::c9");
        assert_eq!(
            personal_notice(&message, &own, active, |_| false),
            message.body.as_deref()
        );
        assert!(personal_notice(&message, &own, Some("ana@example.org::c8"), |_| false).is_none());
        message.from = Some("other.example.org".into());
        assert!(personal_notice(&message, &own, active, |_| false).is_none());
    }

    fn event(from: &str, kind: WaddleCallEventKind) -> WaddleCallEvent {
        WaddleCallEvent {
            from: from.into(),
            to: None,
            sid: "c1".into(),
            kind,
        }
    }

    #[test]
    fn every_jingle_reason_round_trips() {
        use WaddleJingleReason as W;
        for reason in [
            W::AlternativeSession,
            W::Busy,
            W::Cancel,
            W::ConnectivityError,
            W::Decline,
            W::Expired,
            W::FailedApplication,
            W::FailedTransport,
            W::GeneralError,
            W::Gone,
            W::IncompatibleParameters,
            W::MediaError,
            W::SecurityError,
            W::Success,
            W::Timeout,
            W::UnsupportedApplications,
            W::UnsupportedTransports,
        ] {
            assert_eq!(reason_to(reason_from(reason)), reason);
        }
    }

    #[test]
    fn a_propose_arrives_with_its_sender_and_media() {
        let parsed = call_event_from(event(
            "bob@example.org/phone",
            WaddleCallEventKind::Propose {
                media: WaddleCallMedia {
                    audio: true,
                    video: true,
                },
            },
        ))
        .unwrap();
        assert_eq!(parsed.from.as_str(), "bob@example.org/phone");
        assert_eq!(parsed.sid, "c1");
        assert_eq!(
            parsed.kind,
            CallEventKind::Propose(CallMedia {
                audio: true,
                video: true
            })
        );
    }

    #[test]
    fn credentials_and_reasons_cross_unchanged() {
        let parsed = call_event_from(event(
            "bob@example.org/phone",
            WaddleCallEventKind::SessionAccept {
                join: WaddleLiveKitJoin {
                    url: "wss://sfu.example".into(),
                    room: "room".into(),
                    identity: "alice".into(),
                    token: "t".into(),
                },
                media: WaddleCallMedia {
                    audio: true,
                    video: false,
                },
            },
        ))
        .unwrap();
        let CallEventKind::SessionAccept { join, media } = parsed.kind else {
            panic!("session accept");
        };
        assert_eq!((join.room.as_str(), join.token.as_str()), ("room", "t"));
        assert_eq!(media, CallMedia::AUDIO);

        let parsed = call_event_from(event(
            "bob@example.org/phone",
            WaddleCallEventKind::Reject {
                reason: Some(WaddleJingleReason::Expired),
                tie_break: true,
            },
        ))
        .unwrap();
        assert_eq!(
            parsed.kind,
            CallEventKind::Reject {
                reason: Some(JingleReason::Expired),
                tie_break: true
            }
        );
    }

    #[test]
    fn a_malformed_sender_is_dropped() {
        assert!(call_event_from(event("not a jid@", WaddleCallEventKind::Ringing)).is_none());
    }
}
