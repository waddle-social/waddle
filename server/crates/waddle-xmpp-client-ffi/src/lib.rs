//! UniFFI FFI bridge exposing the Waddle XMPP client to Swift.

uniffi::setup_scaffolding!("waddle_xmpp_client");

use std::sync::Arc;

use jid::{BareJid, FullJid};
use minidom::Element;
use tokio::sync::{watch, Mutex, RwLock};
use url::Url;

mod blocking;
mod boundary_convert;
mod calendar;
mod call_admission;
mod call_lifecycle;
mod calls;
mod community_admin;
mod consistent_color;
mod convert;
mod error;
mod event_planning;
mod extension_commands;
mod federation;
mod group_dm;
mod home_server;
mod inbox_verbs;
mod jid_parts;
mod messaging;
mod messaging_verbs;
mod muc_invites;
mod muji;
mod notify_settings;
mod ping;
mod profile_verbs;
mod push;
mod remote_spaces;
mod remote_spaces_types;
mod room_admin;
mod roster;
mod safety_scores;
mod send_outcome;
mod services;
mod social_feed;
mod space_images;
mod stanza;
mod status_preference;
mod sticker_verbs;
mod stories;
mod threads;
mod types;

#[cfg(test)]
mod activity_tests;
#[cfg(test)]
mod blocking_tests;
#[cfg(test)]
mod call_lifecycle_tests;
#[cfg(test)]
mod calls_tests;
#[cfg(test)]
mod client_tests;
#[cfg(test)]
mod community_admin_tests;
#[cfg(test)]
mod display_names_tests;
#[cfg(test)]
mod extension_commands_tests;
#[cfg(test)]
mod federation_tests;
#[cfg(test)]
mod group_dm_tests;
#[cfg(test)]
mod inbox_tests;
#[cfg(test)]
mod messaging_verbs_tests;
#[cfg(test)]
mod muc_invites_tests;
#[cfg(test)]
mod muji_tests;
#[cfg(test)]
mod notify_settings_tests;
#[cfg(test)]
mod ping_tests;
#[cfg(test)]
mod private_publish_tests;
#[cfg(test)]
mod profile_verbs_tests;
#[cfg(test)]
mod push_tests;
#[cfg(test)]
mod remote_spaces_tests;
#[cfg(test)]
mod room_admin_tests;
#[cfg(test)]
mod roster_tests;
#[cfg(test)]
mod safety_scores_tests;
#[cfg(test)]
mod social_feed_tests;
#[cfg(test)]
mod status_preference_tests;
#[cfg(test)]
mod sticker_verbs_tests;
#[cfg(test)]
mod stories_tests;
#[cfg(test)]
mod test_support;

pub use calendar::{
    expand_community_event, WaddleCalendarDate, WaddleEvent, WaddleEventAttendee,
    WaddleEventOccurrence, WaddleEventOverride, WaddleEventParticipation, WaddleRecurrence,
    WaddleRecurrenceEnd, WaddleRecurrenceFrequency, WaddleWeekday,
};
pub use call_admission::WaddleKnockStatus;
pub use call_lifecycle::{
    WaddleCallDurationBucket, WaddleCallEndReason, WaddleCallLifecycleKind,
    WaddleCallLifecycleReport, WaddleCallLifecycleReportOutcome, WaddleCallReconnectBucket,
    WaddleCallSetupOutcome,
};
pub use community_admin::{
    WaddleAdminChannelAffiliationEntry, WaddleAdminChannelListEntry,
    WaddleAdminChannelOccupantEntry, WaddleAdminChannelRef, WaddleAdminChannelsAffiliationsArgs,
    WaddleAdminChannelsAffiliationsPage, WaddleAdminChannelsCreateArgs,
    WaddleAdminChannelsKickResult, WaddleAdminChannelsListArgs, WaddleAdminChannelsListPage,
    WaddleAdminChannelsOccupantsArgs, WaddleAdminChannelsOccupantsPage,
    WaddleAdminChannelsSetAffiliationResult, WaddleAdminChannelsUpdateArgs, WaddleAdminSpaceEntry,
    WaddleAdminSpaceMemberEntry, WaddleAdminSpaceRef, WaddleAdminSpacesCreateArgs,
    WaddleAdminSpacesListArgs, WaddleAdminSpacesListPage, WaddleAdminSpacesMembersArgs,
    WaddleAdminSpacesMembersPage, WaddleAdminSpacesSetRoleResult, WaddleAdminSpacesUpdateArgs,
    WaddleAdminUserEntry, WaddleAdminUsersPage, WaddleSpaceRole,
};
pub use error::WaddleError;
pub use event_planning::{
    WaddleAttendanceStatus, WaddlePlanningItem, WaddlePlanningKind, WaddlePlanningOption,
    WaddlePlanningStatus,
};
pub use group_dm::WaddleGroupDmHistoryAccess;
pub use home_server::{
    WaddleDiscoveredHomeServer, WaddleHomeServerInputError, WaddleHomeServerLookup,
    WaddleHomeServerSource,
};
pub use inbox_verbs::{WaddleInboxMessageContent, WaddleInboxReadFilter};
pub use messaging_verbs::WaddleMessageAudience;
pub use muc_invites::{
    WaddleMucInvitation, WaddleMucInvitationContinuation, WaddleMucInvitationDecline,
    WaddleMucInvitationEvent,
};
pub use notify_settings::{
    WaddleBookmarkItem, WaddleDmBookmarkItem, WaddleNotifyMode, WaddleRoomMembership,
    WaddleSetDmNotificationModeOutcome, WaddleSetRoomMembershipOutcome,
    WaddleSetRoomNotificationModeOutcome,
};
pub use profile_verbs::{WaddleActivity, WaddleMood, WaddlePepProfile, WaddleTune, WaddleVCard4};
pub use remote_spaces_types::{
    WaddleAddOutcome, WaddleFollowedRoom, WaddleFollowedSpace, WaddleFollowedSpaceStore,
    WaddleRemoteRoom, WaddleRemoteSpace, WaddleRemoteSpaceEvent, WaddleRemoteSpaceListener,
    WaddleRemovalOutcome, WaddleServerListing, WaddleSpaceAddress,
};
pub use room_admin::{
    WaddlePinPermission, WaddleRoomConfig, WaddleRoomConfigPatch, WaddleRoomMemberEntry,
    WaddleUserSearchEntry, WaddleWaitingRoomLevel,
};
pub use roster::WaddleRosterContact;
pub use services::WaddleAccountServices;
pub use social_feed::{WaddleFeedEntry, WaddleFeedPost, WaddleFeedSource};
pub use space_images::{WaddleSpaceImage, WaddleSpaceImageKind};
pub use status_preference::{WaddleManualStatus, WaddleStatusPreference};
pub use stories::{
    WaddleStory, WaddleStoryPost, WaddleStoryReaction, WaddleStoryReactions, WaddleStoryRead,
};
pub use threads::{
    WaddleThreadCallAnchor, WaddleThreadCallEnded, WaddleThreadEntry, WaddleThreadSort,
    WaddleThreadStatusFilter, WaddleThreadsPage,
};
pub use types::*;

use convert::{dispatch_event, ends_session};
use waddle_xmpp_client::messaging::SendMessageOptions;
use waddle_xmpp_client::messaging::SessionId;
use waddle_xmpp_client::{
    AccessToken, ClientConfig, ClientHandle, ConnectionConfig, DisplayNameDirectory,
    OAuthBearerConfig, WebSocketConfig,
};
use waddle_xmpp_client::{ClientResource, XmppClient};

// ── Main client object ───────────────────────────────────────────────────────

/// A replacement connection gets a new write queue. Waiters keep their
/// original session, never the handle of a later connection.
struct LiveSession<C> {
    driver: C,
    story_writes: Mutex<()>,
    status_writes: Mutex<()>,
    // A replacement may retire the session between driver polls, never
    // in the middle of handing off a command.
    admission: RwLock<()>,
    retired: watch::Sender<bool>,
}

impl<C> LiveSession<C> {
    fn new(driver: C) -> Self {
        Self {
            driver,
            story_writes: Mutex::new(()),
            status_writes: Mutex::new(()),
            admission: RwLock::new(()),
            retired: watch::Sender::new(false),
        }
    }
}

type SessionSlot<C> = Mutex<Option<Arc<LiveSession<C>>>>;

/// Cancel queued and pending writes before a new session can take their place,
/// those already in the old driver's queue included. A request already
/// accepted by the transport cannot be recalled.
async fn replace_session<C>(
    slot: &SessionSlot<C>,
    next: Option<Arc<LiveSession<C>>>,
) -> Option<Arc<LiveSession<C>>> {
    let mut current = slot.lock().await;
    if let Some(old) = current.as_ref() {
        let _exclusive = old.admission.write().await;
        old.retired.send_replace(true);
    }
    std::mem::replace(&mut *current, next)
}

#[derive(uniffi::Object)]
pub struct WaddleClient {
    config: WaddleConfig,
    // Stored as Arc<Box<...>> so the constructor can take a Box (UniFFI callback_interface
    // generates FfiConverter for Box<dyn Trait>, not Arc<dyn Trait>).
    listener: Arc<Box<dyn WaddleEventListener>>,
    handle: SessionSlot<ClientHandle>,
    /// Serializes XEP-0430 inbox queries: `messages='false'`
    /// responses carry no MAM `queryid`, so entry correlation relies
    /// on a single in-flight query — the invariant the wasm driver
    /// enforces by deferring overlapping `SendInboxQuery` commands.
    inbox_query_gate: Mutex<()>,
    /// Display names learned across this client's sessions, keyed by real
    /// bare JID. Every session's runtime records into it, so names survive
    /// a reconnect.
    display_names: DisplayNameDirectory,
    /// This session's discovered services ([`services`]).
    services: Mutex<services::ServiceCache>,
    /// The Spaces this account follows on other servers ([`remote_spaces`]).
    remote_spaces: Arc<remote_spaces::RemoteSpaceState>,
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    #[uniffi::constructor]
    pub fn new(config: WaddleConfig, listener: Box<dyn WaddleEventListener>) -> Arc<Self> {
        Arc::new(Self {
            config,
            listener: Arc::new(listener),
            handle: Mutex::new(None),
            inbox_query_gate: Mutex::new(()),
            display_names: DisplayNameDirectory::new(),
            services: Mutex::default(),
            remote_spaces: Arc::default(),
        })
    }

    /// The display name learned for the bare JID `jid` (XEP-0172 `<nick/>`
    /// on messages, room presence and history, directory search results,
    /// fetched vCards). `None` when the account was never seen named or
    /// `jid` is not a bare JID: show the localpart instead. Display only;
    /// identify people by JID.
    pub fn display_name(&self, jid: String) -> Option<String> {
        let jid = jid.parse::<BareJid>().ok()?;
        self.display_names.display_name(&jid)
    }

    pub async fn connect(&self) {
        let jid: BareJid = match self.config.jid.parse() {
            Ok(j) => j,
            Err(e) => {
                self.emit_error(format!("Invalid JID: {e}"));
                return;
            }
        };

        let domain: BareJid = match jid.domain().to_string().parse() {
            Ok(d) => d,
            Err(e) => {
                self.emit_error(format!("Invalid domain: {e}"));
                return;
            }
        };

        let url: Url = match self.config.server_url.parse() {
            Ok(u) => u,
            Err(e) => {
                self.emit_error(format!("Invalid server URL: {e}"));
                return;
            }
        };

        let transport = match WebSocketConfig::try_new(url) {
            Ok(t) => t,
            Err(e) => {
                self.emit_error(format!("Invalid WebSocket config: {e}"));
                return;
            }
        };

        let resource = match ClientResource::try_new(&self.config.resource) {
            Ok(r) => r,
            Err(e) => {
                self.emit_error(format!("Invalid resource: {e}"));
                return;
            }
        };

        let auth =
            OAuthBearerConfig::try_new(jid, resource, AccessToken::new(&self.config.access_token));
        let auth = match auth {
            Ok(a) => a,
            Err(e) => {
                self.emit_error(format!("Invalid auth config: {e}"));
                return;
            }
        };

        let mut client_config =
            match ClientConfig::try_new(ConnectionConfig::new(domain), transport, auth) {
                Ok(c) => c,
                Err(e) => {
                    self.emit_error(format!("Invalid client config: {e}"));
                    return;
                }
            };
        apply_resumability(&mut client_config, self.config.resumable);

        let xmpp_client = match XmppClient::try_new(client_config) {
            Ok(c) => c,
            Err(e) => {
                self.emit_error(format!("Failed to create XMPP client: {e}"));
                return;
            }
        };

        let driver = match xmpp_client.driver() {
            Ok(d) => d.with_display_names(self.display_names.clone()),
            Err(e) => {
                self.emit_error(format!("Failed to create driver: {e}"));
                return;
            }
        };

        let client_handle = match driver.connect().await {
            Ok(h) => h,
            Err(e) => {
                self.emit_error(format!("Failed to connect: {e}"));
                return;
            }
        };

        let mut events = client_handle.events();
        let account_bare_jid = self.config.jid.split('/').next().unwrap_or("").to_string();
        let listener = Arc::clone(&self.listener);
        let remote_spaces = Arc::clone(&self.remote_spaces);
        let session_handle = client_handle.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        // Stop at the session's end so `Disconnected` is
                        // reported once, whichever side closed.
                        let ended = ends_session(&event);
                        remote_spaces::observe_event(
                            &remote_spaces,
                            &session_handle,
                            &account_bare_jid,
                            &event,
                        );
                        dispatch_event(event, &account_bare_jid, &**listener);
                        if ended {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        listener.on_event(WaddleClientEvent::Disconnected);
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });

        self.services.lock().await.reset();
        replace_session(
            &self.handle,
            Some(Arc::new(LiveSession::new(client_handle))),
        )
        .await;
    }

    pub async fn disconnect(&self) {
        self.services.lock().await.reset();
        let handle = replace_session(&self.handle, None).await;
        if let Some(h) = handle {
            let _ = h.driver.disconnect().await;
        } else {
            // The Swift coordinator may discover a stale online state after
            // the FFI handle has already ended. Surface the terminal state so
            // its normal reconnect loop can proceed.
            self.listener.on_event(WaddleClientEvent::Disconnected);
        }
    }
}

/// Map [`WaddleConfig::resumable`] onto the XEP-0198 `<enable/>` the
/// client sends: a non-resumable session asks for no resumption at all
/// (no `resume`, no `max`), so the server ends it on the first drop.
pub(crate) fn apply_resumability(config: &mut ClientConfig, resumable: bool) {
    let stream_management = &mut config.session.stream_management;
    stream_management.allow_resume = resumable;
    if !resumable {
        stream_management.resume_max = None;
        stream_management.resume_state = None;
    }
}

// ── Send helpers ────────────────────────────────────────────────────────────

impl WaddleClient {
    /// Emit a human-readable diagnostic through the single-event
    /// listener. Every internal failure path funnels through here so
    /// diagnostics stay out of the typed payload variants.
    pub(crate) fn emit_error(&self, description: String) {
        self.listener
            .on_event(WaddleClientEvent::Error { description });
    }

    /// Send a built stanza fire-and-forget. Returns `true` on success.
    /// On failure (not connected, transport closed) emits an
    /// `Error` event and returns `false` so callers can short-circuit.
    ///
    /// Holds the client mutex only long enough to clone the
    /// [`ClientHandle`] (cheap — it is `Arc`-backed) and releases
    /// before awaiting the underlying send. Holding across the
    /// `send_stanza` await would be safe today (it returns once the
    /// stanza hits the command channel) but matches the same shape
    /// used by `send_iq_or_error`, which *must* release because
    /// `send_iq` awaits the correlated server reply.
    async fn send_stanza_or_error(&self, stanza: Element, op: &'static str) -> bool {
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        match handle.send_stanza(stanza).await {
            Ok(()) => true,
            Err(e) => {
                self.emit_error(format!("{op} failed: {e}"));
                false
            }
        }
    }

    /// Send a built IQ and await its correlated result. Returns
    /// `true` on `<iq type='result'>`, `false` on `<iq type='error'>`
    /// or transport failure (with an `Error` event for both).
    ///
    /// Clones the [`ClientHandle`] under the mutex and **drops the
    /// guard before awaiting** the IQ response. `send_iq` blocks on
    /// a `oneshot::Receiver` until the server replies — holding the
    /// mutex across that wait would serialise every concurrent
    /// FFI call against the slowest in-flight IQ.
    async fn send_iq_or_error(&self, stanza: Element, op: &'static str) -> bool {
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        // Bounded like the fetch-style methods: `send_iq` itself never
        // times out, so a server that accepts but never answers would
        // otherwise suspend the caller's `await` forever.
        match crate::messaging_verbs::send_iq_with_timeout(&handle, stanza).await {
            Ok(_) => true,
            Err(e) => {
                self.emit_error(format!("{op} failed: {e}"));
                false
            }
        }
    }

    /// Convert send options, letting a typed `@Display Name` resolve for
    /// every mention target whose display name this client has learned.
    pub(crate) fn resolve_send_options(
        &self,
        options: WaddleSendOptions,
    ) -> Result<SendMessageOptions, String> {
        let mut options = convert::send_options_from_ffi(options)?;
        if let Some(directory) = options.mention_directory.as_mut() {
            directory.fill_display_names(&self.display_names);
        }
        Ok(options)
    }

    /// The client's display-name directory.
    pub(crate) fn display_names(&self) -> &DisplayNameDirectory {
        &self.display_names
    }

    /// The account's bare JID, the item id and author this account
    /// publishes under.
    pub(crate) fn account_bare_jid(&self) -> Result<BareJid, WaddleError> {
        self.config
            .jid
            .parse::<jid::Jid>()
            .map(|jid| jid.to_bare())
            .map_err(|_| WaddleError::InvalidJid)
    }

    async fn clone_session(&self) -> Option<Arc<LiveSession<ClientHandle>>> {
        let session = self.handle.lock().await.clone();
        if session.is_none() {
            self.emit_error("Not connected".to_string());
        }
        session
    }

    async fn clone_handle(&self) -> Option<ClientHandle> {
        self.clone_session()
            .await
            .map(|session| session.driver.clone())
    }

    fn parse_full_jid(&self, value: &str, op: &'static str) -> Option<FullJid> {
        match value.parse::<FullJid>() {
            Ok(j) => Some(j),
            Err(e) => {
                self.emit_error(format!("{op} failed: invalid full JID '{value}': {e}"));
                None
            }
        }
    }

    fn parse_bare_jid(&self, value: &str, op: &'static str) -> Option<BareJid> {
        match value.parse::<BareJid>() {
            Ok(j) => Some(j),
            Err(e) => {
                self.emit_error(format!("{op} failed: invalid bare JID '{value}': {e}"));
                None
            }
        }
    }

    fn parse_jid(&self, value: &str, op: &'static str) -> Option<jid::Jid> {
        match value.parse::<jid::Jid>() {
            Ok(j) => Some(j),
            Err(e) => {
                self.emit_error(format!("{op} failed: invalid JID '{value}': {e}"));
                None
            }
        }
    }

    /// Wrap a caller-supplied id in [`SessionId`] after rejecting
    /// empty or whitespace-only inputs. XEP-0166 §7 uses `sid` as
    /// the correlation key for every later stanza in the call; a
    /// whitespace-only string passes the empty check but never
    /// matches anything on the wire, leaving the call UI in a
    /// stuck state. `SessionId(String)` is a thin newtype with no
    /// runtime check, so this method is the gate.
    fn parse_session_id(&self, value: String, op: &'static str) -> Option<SessionId> {
        if value.trim().is_empty() {
            self.emit_error(format!(
                "{op} failed: session id must be a non-empty, non-whitespace string"
            ));
            return None;
        }
        Some(SessionId(value))
    }
}
