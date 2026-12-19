//! 1:1 Voice Calls: pure XEP-0353 + XEP-0166 `CallEngine` state machine,
//! XEP-0215 ICE server mapper, LiveKit `MediaSession` (`PlatformAudio`), and
//! global `CallCoordinator` across all accounts (one active call slot).

use std::sync::Arc;
use std::time::{Duration, Instant};

use livekit::prelude::{
    LocalAudioTrack, LocalTrack, PlatformAudio, Room, RoomEvent, RoomOptions, TrackPublishOptions,
    TrackSource,
};
use livekit::webrtc::peer_connection_factory::IceServer;
use tokio::sync::mpsc;
use waddle_xmpp_client_ffi::{
    WaddleCallEvent, WaddleCallEventKind, WaddleClient, WaddleExternalService,
    WaddleExternalServiceTransport, WaddleExternalServiceType, WaddleJingleReason,
    WaddleLiveKitJoin,
};

use crate::core::accounts::AccountKey;
use crate::core::runtime;

pub const RING_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    Idle,
    OutgoingProposing,
    OutgoingRinging,
    IncomingRinging,
    Connecting,
    Active,
    Reconnecting,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSlot {
    pub account_key: AccountKey,
    pub sid: String,
    pub peer_jid: String,
    pub peer_full_jid: Option<String>,
    pub phase: CallPhase,
    pub muted: bool,
    pub started_at: Option<Instant>,
    pub phase_started_at: Instant,
    pub end_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CallEffect {
    SendPropose {
        peer_bare: String,
        sid: String,
    },
    SendRinging {
        peer_full: String,
        sid: String,
    },
    SendProceed {
        peer_full: String,
        sid: String,
    },
    SendReject {
        peer_full: String,
        sid: String,
    },
    SendRejectTieBreak {
        peer_full: String,
        sid: String,
    },
    SendRetract {
        peer_bare: String,
        sid: String,
    },
    SendSessionInitiate {
        peer_full: String,
        sid: String,
    },
    SendSessionAccept {
        peer_full: String,
        sid: String,
    },
    SendTerminateAndFinish {
        peer_full: String,
        sid: String,
        reason: WaddleJingleReason,
    },
    StartMedia {
        sid: String,
        join: WaddleLiveKitJoin,
    },
    StopMedia,
    ShowIncomingNotification {
        account_key: AccountKey,
        sid: String,
        caller: String,
    },
    ClearIncomingNotification {
        sid: String,
    },
}

/// Pure call reducer managing the single active call slot across all accounts.
#[derive(Debug, Default)]
pub struct CallEngine {
    pub slot: Option<CallSlot>,
}

impl CallEngine {
    pub fn start_outgoing(
        &mut self,
        account_key: AccountKey,
        peer_bare: String,
        sid: String,
        now: Instant,
    ) -> Result<Vec<CallEffect>, &'static str> {
        if self
            .slot
            .as_ref()
            .is_some_and(|s| s.phase != CallPhase::Idle && s.phase != CallPhase::Ended)
        {
            return Err("another call is already active");
        }
        self.slot = Some(CallSlot {
            account_key,
            sid: sid.clone(),
            peer_jid: peer_bare.clone(),
            peer_full_jid: None,
            phase: CallPhase::OutgoingProposing,
            muted: false,
            started_at: None,
            phase_started_at: now,
            end_reason: None,
        });
        Ok(vec![CallEffect::SendPropose { peer_bare, sid }])
    }

    pub fn answer_incoming(&mut self, sid: &str, now: Instant) -> Vec<CallEffect> {
        let Some(slot) = self.slot.as_mut() else {
            return Vec::new();
        };
        if slot.sid != sid || slot.phase != CallPhase::IncomingRinging {
            return Vec::new();
        }
        let Some(peer_full) = slot.peer_full_jid.clone() else {
            return Vec::new();
        };
        slot.phase = CallPhase::Connecting;
        slot.phase_started_at = now;
        vec![
            CallEffect::ClearIncomingNotification {
                sid: sid.to_owned(),
            },
            CallEffect::SendProceed {
                peer_full,
                sid: sid.to_owned(),
            },
        ]
    }

    pub fn decline_incoming(&mut self, sid: &str, now: Instant) -> Vec<CallEffect> {
        let Some(slot) = self.slot.as_mut() else {
            return Vec::new();
        };
        if slot.sid != sid || slot.phase != CallPhase::IncomingRinging {
            return Vec::new();
        }
        let peer_full = slot
            .peer_full_jid
            .clone()
            .unwrap_or_else(|| slot.peer_jid.clone());
        slot.phase = CallPhase::Ended;
        slot.phase_started_at = now;
        slot.end_reason = Some("Declined".into());
        vec![
            CallEffect::ClearIncomingNotification {
                sid: sid.to_owned(),
            },
            CallEffect::SendReject {
                peer_full,
                sid: sid.to_owned(),
            },
        ]
    }

    pub fn toggle_mute(&mut self) {
        if let Some(slot) = self.slot.as_mut() {
            slot.muted = !slot.muted;
        }
    }

    pub fn hangup(&mut self, now: Instant) -> Vec<CallEffect> {
        let Some(slot) = self.slot.as_mut() else {
            return Vec::new();
        };
        let sid = slot.sid.clone();
        let effects = match slot.phase {
            CallPhase::OutgoingProposing | CallPhase::OutgoingRinging => vec![
                CallEffect::SendRetract {
                    peer_bare: slot.peer_jid.clone(),
                    sid,
                },
                CallEffect::StopMedia,
            ],
            CallPhase::IncomingRinging => {
                let peer_full = slot
                    .peer_full_jid
                    .clone()
                    .unwrap_or_else(|| slot.peer_jid.clone());
                vec![
                    CallEffect::ClearIncomingNotification { sid: sid.clone() },
                    CallEffect::SendReject { peer_full, sid },
                ]
            }
            CallPhase::Connecting | CallPhase::Active | CallPhase::Reconnecting => {
                let peer_full = slot
                    .peer_full_jid
                    .clone()
                    .unwrap_or_else(|| slot.peer_jid.clone());
                vec![
                    CallEffect::SendTerminateAndFinish {
                        peer_full,
                        sid,
                        reason: WaddleJingleReason::Success,
                    },
                    CallEffect::StopMedia,
                ]
            }
            CallPhase::Idle | CallPhase::Ended => Vec::new(),
        };
        slot.phase = CallPhase::Ended;
        slot.phase_started_at = now;
        slot.end_reason = Some("Call ended".into());
        effects
    }

    pub fn on_xmpp_event(
        &mut self,
        account_key: &AccountKey,
        event: &WaddleCallEvent,
        now: Instant,
    ) -> Vec<CallEffect> {
        let sender_bare = event
            .from
            .split('/')
            .next()
            .unwrap_or(&event.from)
            .to_owned();
        match &event.kind {
            WaddleCallEventKind::Propose { media } => {
                if !media.audio {
                    return Vec::new();
                }
                if let Some(existing) = self.slot.as_ref() {
                    if existing.phase != CallPhase::Idle && existing.phase != CallPhase::Ended {
                        // XEP-0353 glare tie-break by lexicographically lower sid.
                        if existing.account_key == *account_key
                            && existing.peer_jid.eq_ignore_ascii_case(&sender_bare)
                            && matches!(
                                existing.phase,
                                CallPhase::OutgoingProposing | CallPhase::OutgoingRinging
                            )
                            && event.sid < existing.sid
                        {
                            // Incoming wins glare: accept new incoming proposal.
                            let old_sid = existing.sid.clone();
                            let old_peer = existing.peer_jid.clone();
                            self.slot = Some(CallSlot {
                                account_key: account_key.clone(),
                                sid: event.sid.clone(),
                                peer_jid: sender_bare.clone(),
                                peer_full_jid: Some(event.from.clone()),
                                phase: CallPhase::IncomingRinging,
                                muted: false,
                                started_at: None,
                                phase_started_at: now,
                                end_reason: None,
                            });
                            return vec![
                                CallEffect::SendRetract {
                                    peer_bare: old_peer,
                                    sid: old_sid,
                                },
                                CallEffect::SendRinging {
                                    peer_full: event.from.clone(),
                                    sid: event.sid.clone(),
                                },
                                CallEffect::ShowIncomingNotification {
                                    account_key: account_key.clone(),
                                    sid: event.sid.clone(),
                                    caller: sender_bare,
                                },
                            ];
                        }
                        return vec![CallEffect::SendRejectTieBreak {
                            peer_full: event.from.clone(),
                            sid: event.sid.clone(),
                        }];
                    }
                }
                self.slot = Some(CallSlot {
                    account_key: account_key.clone(),
                    sid: event.sid.clone(),
                    peer_jid: sender_bare.clone(),
                    peer_full_jid: Some(event.from.clone()),
                    phase: CallPhase::IncomingRinging,
                    muted: false,
                    started_at: None,
                    phase_started_at: now,
                    end_reason: None,
                });
                vec![
                    CallEffect::SendRinging {
                        peer_full: event.from.clone(),
                        sid: event.sid.clone(),
                    },
                    CallEffect::ShowIncomingNotification {
                        account_key: account_key.clone(),
                        sid: event.sid.clone(),
                        caller: sender_bare,
                    },
                ]
            }
            WaddleCallEventKind::Ringing => {
                if let Some(slot) = self.slot.as_mut() {
                    if slot.account_key == *account_key
                        && slot.sid == event.sid
                        && slot.peer_jid.eq_ignore_ascii_case(&sender_bare)
                        && slot.phase == CallPhase::OutgoingProposing
                    {
                        slot.phase = CallPhase::OutgoingRinging;
                        slot.peer_full_jid = Some(event.from.clone());
                    }
                }
                Vec::new()
            }
            WaddleCallEventKind::Proceed => {
                if let Some(slot) = self.slot.as_mut() {
                    if slot.account_key == *account_key
                        && slot.sid == event.sid
                        && slot.peer_jid.eq_ignore_ascii_case(&sender_bare)
                        && matches!(
                            slot.phase,
                            CallPhase::OutgoingProposing | CallPhase::OutgoingRinging
                        )
                    {
                        slot.phase = CallPhase::Connecting;
                        slot.peer_full_jid = Some(event.from.clone());
                        slot.phase_started_at = now;
                        return vec![CallEffect::SendSessionInitiate {
                            peer_full: event.from.clone(),
                            sid: event.sid.clone(),
                        }];
                    }
                }
                Vec::new()
            }
            WaddleCallEventKind::SessionInitiate { join, .. } => {
                if let Some(slot) = self.slot.as_mut() {
                    if slot.account_key == *account_key
                        && slot.sid == event.sid
                        && slot.peer_jid.eq_ignore_ascii_case(&sender_bare)
                        && matches!(
                            slot.phase,
                            CallPhase::IncomingRinging
                                | CallPhase::Connecting
                                | CallPhase::OutgoingProposing
                                | CallPhase::OutgoingRinging
                        )
                    {
                        slot.phase = CallPhase::Connecting;
                        slot.peer_full_jid = Some(event.from.clone());
                        return vec![
                            CallEffect::SendSessionAccept {
                                peer_full: event.from.clone(),
                                sid: event.sid.clone(),
                            },
                            CallEffect::StartMedia {
                                sid: event.sid.clone(),
                                join: join.clone(),
                            },
                        ];
                    }
                }
                Vec::new()
            }
            WaddleCallEventKind::SessionAccept { join, .. } => {
                if let Some(slot) = self.slot.as_mut() {
                    if slot.account_key == *account_key
                        && slot.sid == event.sid
                        && slot.peer_jid.eq_ignore_ascii_case(&sender_bare)
                        && slot.phase == CallPhase::Connecting
                    {
                        return vec![CallEffect::StartMedia {
                            sid: event.sid.clone(),
                            join: join.clone(),
                        }];
                    }
                }
                Vec::new()
            }
            WaddleCallEventKind::Reject { .. }
            | WaddleCallEventKind::Retract { .. }
            | WaddleCallEventKind::Finish { .. }
            | WaddleCallEventKind::SessionTerminate { .. } => {
                if let Some(slot) = self.slot.as_mut() {
                    if slot.account_key == *account_key
                        && slot.sid == event.sid
                        && slot.peer_jid.eq_ignore_ascii_case(&sender_bare)
                        && slot.phase != CallPhase::Ended
                    {
                        slot.phase = CallPhase::Ended;
                        slot.phase_started_at = now;
                        slot.end_reason = Some("Call ended".into());
                        return vec![
                            CallEffect::ClearIncomingNotification {
                                sid: event.sid.clone(),
                            },
                            CallEffect::StopMedia,
                        ];
                    }
                }
                Vec::new()
            }
        }
    }

    pub fn on_media_event(&mut self, event: &MediaEvent, now: Instant) {
        let Some(slot) = self.slot.as_mut() else {
            return;
        };
        match event {
            MediaEvent::Connected { sid } if slot.sid == *sid => {
                slot.phase = CallPhase::Active;
                slot.started_at.get_or_insert(now);
            }
            MediaEvent::Reconnecting { sid } if slot.sid == *sid => {
                slot.phase = CallPhase::Reconnecting;
            }
            MediaEvent::Reconnected { sid } if slot.sid == *sid => {
                slot.phase = CallPhase::Active;
            }
            MediaEvent::Failed { sid } | MediaEvent::Lost { sid } if slot.sid == *sid => {
                slot.phase = CallPhase::Ended;
                slot.end_reason = Some("Media connection failed".into());
            }
            _ => {}
        }
    }

    pub fn tick_timeout(&mut self, now: Instant) -> Vec<CallEffect> {
        let Some(slot) = self.slot.as_ref() else {
            return Vec::new();
        };
        if matches!(
            slot.phase,
            CallPhase::OutgoingProposing
                | CallPhase::OutgoingRinging
                | CallPhase::IncomingRinging
                | CallPhase::Connecting
        ) && now.saturating_duration_since(slot.phase_started_at) >= RING_TIMEOUT
        {
            return self.hangup(now);
        }
        Vec::new()
    }
}

// ── XEP-0215 ICE Server Mapping ──────────────────────────────────────────────

/// Convert advertised XEP-0215 services into WebRTC `IceServer` records.
pub fn ice_servers_from_ffi(services: &[WaddleExternalService]) -> Vec<IceServer> {
    services
        .iter()
        .filter_map(|service| {
            let host = if service.host.contains(':') {
                format!("[{}]", service.host)
            } else {
                service.host.clone()
            };
            let host_port = match service.port {
                Some(port) => format!("{host}:{port}"),
                None => host,
            };
            if service.service_type == WaddleExternalServiceType::Stun {
                return Some(IceServer {
                    urls: vec![format!("stun:{host_port}")],
                    username: String::new(),
                    password: String::new(),
                });
            }
            let username = service.username.clone()?;
            let password = service.password.clone()?;
            let scheme = match service.service_type {
                WaddleExternalServiceType::Turn => "turn",
                WaddleExternalServiceType::Turns => "turns",
                WaddleExternalServiceType::Stun => unreachable!(),
            };
            let uri = match service.transport {
                Some(WaddleExternalServiceTransport::Udp) => {
                    format!("{scheme}:{host_port}?transport=udp")
                }
                Some(WaddleExternalServiceTransport::Tcp) => {
                    format!("{scheme}:{host_port}?transport=tcp")
                }
                None => format!("{scheme}:{host_port}"),
            };
            Some(IceServer {
                urls: vec![uri],
                username,
                password,
            })
        })
        .collect()
}

// ── LiveKit Media Session (`PlatformAudio`) ──────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    Connected {
        sid: String,
    },
    Failed {
        sid: String,
    },
    Reconnecting {
        sid: String,
    },
    Reconnected {
        sid: String,
    },
    Lost {
        sid: String,
    },
    Devices {
        sid: String,
        inputs: Vec<AudioDevice>,
        outputs: Vec<AudioDevice>,
    },
}

enum MediaCommand {
    Mute(bool),
    Input(String),
    Output(String),
    Close,
}

pub struct MediaSession {
    cmd_tx: mpsc::UnboundedSender<MediaCommand>,
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(MediaCommand::Close);
    }
}

impl MediaSession {
    pub fn start(
        sid: String,
        join: WaddleLiveKitJoin,
        client: Option<Arc<WaddleClient>>,
        initial_muted: bool,
        event_tx: async_channel::Sender<MediaEvent>,
    ) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<MediaCommand>();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let close_tx = cmd_tx.clone();
        let hook_id = runtime::register_media_shutdown(
            Box::new(move || {
                let _ = close_tx.send(MediaCommand::Close);
            }),
            done_rx,
        );

        runtime::spawn(async move {
            struct ShutdownGuard {
                hook_id: u64,
                done_tx: tokio::sync::watch::Sender<bool>,
            }
            impl Drop for ShutdownGuard {
                fn drop(&mut self) {
                    let _ = self.done_tx.send(true);
                    runtime::unregister_media_shutdown(self.hook_id);
                }
            }
            let _guard = ShutdownGuard { hook_id, done_tx };

            if crate::core::http::validate_livekit_url(&join.url).is_err() {
                let _ = event_tx.send(MediaEvent::Failed { sid }).await;
                return;
            }

            let ice_servers = if let Some(client) = client {
                tokio::time::timeout(Duration::from_secs(3), client.fetch_external_services())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|list| ice_servers_from_ffi(&list))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut options = RoomOptions::default();
            options.auto_subscribe = true;
            options.rtc_config.ice_servers = ice_servers;

            let Ok((room, mut room_events)) = Room::connect(&join.url, &join.token, options).await
            else {
                let _ = event_tx.send(MediaEvent::Failed { sid }).await;
                return;
            };
            let room = Arc::new(room);

            let Ok(audio) = PlatformAudio::new() else {
                let _ = room.close().await;
                let _ = event_tx.send(MediaEvent::Failed { sid }).await;
                return;
            };

            let inputs: Vec<AudioDevice> = audio
                .recording_devices()
                .map(|d| AudioDevice {
                    id: d.id.to_string(),
                    name: d.name,
                })
                .collect();
            let outputs: Vec<AudioDevice> = audio
                .playout_devices()
                .map(|d| AudioDevice {
                    id: d.id.to_string(),
                    name: d.name,
                })
                .collect();
            let _ = event_tx
                .send(MediaEvent::Devices {
                    sid: sid.clone(),
                    inputs,
                    outputs,
                })
                .await;

            let track = LocalAudioTrack::create_audio_track("microphone", audio.rtc_source());
            if initial_muted {
                track.mute();
            }
            let _ = room
                .local_participant()
                .publish_track(
                    LocalTrack::Audio(track.clone()),
                    TrackPublishOptions {
                        source: TrackSource::Microphone,
                        ..Default::default()
                    },
                )
                .await;

            let _ = event_tx
                .send(MediaEvent::Connected { sid: sid.clone() })
                .await;

            loop {
                tokio::select! {
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(MediaCommand::Mute(m)) => {
                                if m { track.mute(); } else { track.unmute(); }
                            }
                            Some(MediaCommand::Input(id)) => {
                                if let Some(dev) = audio
                                    .recording_devices()
                                    .into_iter()
                                    .find(|d| d.id.as_str() == id)
                                {
                                    let _ = audio.set_recording_device(&dev.id);
                                }
                            }
                            Some(MediaCommand::Output(id)) => {
                                if let Some(dev) = audio
                                    .playout_devices()
                                    .into_iter()
                                    .find(|d| d.id.as_str() == id)
                                {
                                    let _ = audio.set_playout_device(&dev.id);
                                }
                            }
                            Some(MediaCommand::Close) | None => break,
                        }
                    }
                    ev = room_events.recv() => {
                        match ev {
                            Some(RoomEvent::Reconnecting) => {
                                let _ = event_tx.send(MediaEvent::Reconnecting { sid: sid.clone() }).await;
                            }
                            Some(RoomEvent::Reconnected) => {
                                let _ = event_tx.send(MediaEvent::Reconnected { sid: sid.clone() }).await;
                            }
                            Some(RoomEvent::Disconnected { .. }) | None => {
                                let _ = event_tx.send(MediaEvent::Lost { sid: sid.clone() }).await;
                                break;
                            }
                            Some(_) => {}
                        }
                    }
                }
            }

            let _ = room.close().await;
        });

        Self { cmd_tx }
    }

    pub fn set_muted(&self, muted: bool) {
        let _ = self.cmd_tx.send(MediaCommand::Mute(muted));
    }

    pub fn select_input(&self, id: String) {
        let _ = self.cmd_tx.send(MediaCommand::Input(id));
    }

    pub fn select_output(&self, id: String) {
        let _ = self.cmd_tx.send(MediaCommand::Output(id));
    }

    pub fn close(&self) {
        let _ = self.cmd_tx.send(MediaCommand::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::{ice_servers_from_ffi, CallEffect, CallEngine, CallPhase};
    use crate::core::accounts::AccountKey;
    use std::time::Instant;
    use waddle_xmpp_client_ffi::{
        WaddleCallEvent, WaddleCallEventKind, WaddleCallMedia, WaddleExternalService,
        WaddleExternalServiceTransport, WaddleExternalServiceType,
    };

    #[test]
    fn call_engine_handles_outgoing_incoming_and_tie_break() {
        let acc = AccountKey::derive("https://a.example", "alice@a.example");
        let t0 = Instant::now();
        let mut engine = CallEngine::default();
        let effects = engine
            .start_outgoing(acc.clone(), "bob@a.example".into(), "sid-zzz".into(), t0)
            .unwrap();
        assert!(matches!(effects[0], CallEffect::SendPropose { .. }));

        // Lower incoming sid wins tie-break!
        let glare = engine.on_xmpp_event(
            &acc,
            &WaddleCallEvent {
                from: "bob@a.example/phone".into(),
                to: None,
                sid: "sid-aaa".into(),
                kind: WaddleCallEventKind::Propose {
                    media: WaddleCallMedia {
                        audio: true,
                        video: false,
                    },
                },
            },
            t0,
        );
        assert!(glare
            .iter()
            .any(|e| matches!(e, CallEffect::SendRetract { .. })));
        assert_eq!(
            engine.slot.as_ref().unwrap().phase,
            CallPhase::IncomingRinging
        );
        assert_eq!(engine.slot.as_ref().unwrap().sid, "sid-aaa");
    }

    #[test]
    fn on_xmpp_event_ignores_spoofed_peer_or_invalid_phase() {
        let acc = AccountKey::derive("https://a.example", "alice@a.example");
        let t0 = Instant::now();
        let mut engine = CallEngine::default();
        let _ = engine.start_outgoing(acc.clone(), "bob@a.example".into(), "sid-1".into(), t0);

        // Wrong peer with matching sid must not terminate or alter phase.
        let spoof_term = engine.on_xmpp_event(
            &acc,
            &WaddleCallEvent {
                from: "mallory@evil.example/x".into(),
                to: None,
                sid: "sid-1".into(),
                kind: WaddleCallEventKind::SessionTerminate { reason: None },
            },
            t0,
        );
        assert!(spoof_term.is_empty());
        assert_eq!(
            engine.slot.as_ref().unwrap().phase,
            CallPhase::OutgoingProposing
        );

        // SessionAccept before Proceed (Connecting) is ignored.
        let premature = engine.on_xmpp_event(
            &acc,
            &WaddleCallEvent {
                from: "bob@a.example/phone".into(),
                to: None,
                sid: "sid-1".into(),
                kind: WaddleCallEventKind::SessionAccept {
                    media: WaddleCallMedia {
                        audio: true,
                        video: false,
                    },
                    join: waddle_xmpp_client_ffi::WaddleLiveKitJoin {
                        url: "wss://lk.example".into(),
                        room: "room-1".into(),
                        identity: "bob".into(),
                        token: "tok".into(),
                    },
                },
            },
            t0,
        );
        assert!(premature.is_empty());
        assert_eq!(
            engine.slot.as_ref().unwrap().phase,
            CallPhase::OutgoingProposing
        );
    }

    #[test]
    fn ice_mapper_brackets_ipv6_and_skips_turn_without_credentials() {
        let servers = ice_servers_from_ffi(&[
            WaddleExternalService {
                service_type: WaddleExternalServiceType::Stun,
                host: "2001:db8::1".into(),
                port: Some(3478),
                transport: None,
                username: None,
                password: None,
                expires: None,
                restricted: false,
            },
            WaddleExternalService {
                service_type: WaddleExternalServiceType::Turns,
                host: "turn.waddle.social".into(),
                port: Some(5349),
                transport: Some(WaddleExternalServiceTransport::Tcp),
                username: Some("u".into()),
                password: Some("p".into()),
                expires: None,
                restricted: true,
            },
            WaddleExternalService {
                service_type: WaddleExternalServiceType::Turn,
                host: "bad.example".into(),
                port: None,
                transport: None,
                username: None,
                password: None,
                expires: None,
                restricted: true,
            },
        ]);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls[0], "stun:[2001:db8::1]:3478");
        assert_eq!(
            servers[1].urls[0],
            "turns:turn.waddle.social:5349?transport=tcp"
        );
    }
}
