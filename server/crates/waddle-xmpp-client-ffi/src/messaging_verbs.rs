//! Messaging verb exports: reactions (XEP-0444), corrections
//! (XEP-0308), retractions (XEP-0424), moderation (XEP-0425), chat
//! states (XEP-0085), displayed markers (XEP-0333), Message Displayed
//! Synchronization (XEP-0490), and `urn:waddle:pin:0` pins.
//!
//! Every method parses its untyped FFI inputs (JID strings, stanza
//! ids) into typed values immediately, then delegates to the shared
//! `waddle-xmpp-client` builders / extension traits — the same code
//! paths the wasm chat client drives. Send-style methods return
//! `bool` or [`WaddleSendMessageOutcome`]; the two fetch-style methods
//! return `Result<_, WaddleError>`. A direct chat and a MUC are
//! [`WaddleMessageAudience`], not a bare flag.

use std::future::Future;
use std::task::Poll;

use jid::{BareJid, Jid};
use minidom::Element;
use tokio::sync::Mutex;
use uuid::Uuid;

use waddle_xmpp_client::discovery::{
    build_disco_info_iq, parse_disco_info_result, DiscoInfoResult, DiscoveryExt,
};
use waddle_xmpp_client::error::STANZA_CONDITION_ITEM_NOT_FOUND;
use waddle_xmpp_client::mds::{
    build_mds_catchup_iq, build_mds_publish_iq, build_mds_subscribe_iq, parse_mds_catchup_result,
    NS_PUBSUB_PUBLISH_OPTIONS_FEATURE,
};
use waddle_xmpp_client::messaging::{
    build_correction_message, build_link_preview_lookup_iq, build_moderation_message,
    build_pinned_chat_message, build_pinned_message, build_reaction_message,
    build_unpinned_chat_message, build_unpinned_message, eligible_preview_url,
    parse_link_preview_lookup_response, MessagingExt, SendMessageOptions,
};
use waddle_xmpp_client::pin::{build_pin_list_iq, parse_pin_list_response};
use waddle_xmpp_client::private_storage::{
    account_stores_private_data, info_advertises_private_storage,
};
use waddle_xmpp_client::push::CommandDriver;
use waddle_xmpp_client::request::StanzaId;
use waddle_xmpp_client::xep::thread::ThreadRef;
use waddle_xmpp_client::{ClientError, ClientResult};

/// Bound each IQ including enqueue time. The native driver's reply
/// deadline starts only after the command has entered the channel.
pub(crate) const IQ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) async fn send_iq_with_timeout<C: CommandDriver>(
    handle: &C,
    iq: Element,
) -> Result<Element, ClientError> {
    match tokio::time::timeout(IQ_TIMEOUT, handle.send_iq(iq)).await {
        Ok(result) => result,
        Err(_) => Err(ClientError::IqTimeout {
            timeout: IQ_TIMEOUT,
        }),
    }
}

use crate::boundary_convert::jid_domain;
use crate::convert::{
    link_preview_lookup_to_ffi, lookup_status_only, mds_catchup_entry_to_ffi, pin_entry_to_ffi,
};
use crate::error::client_error_to_waddle;
use crate::send_outcome::send_failure_outcome;
use crate::{
    LiveSession, WaddleChatState, WaddleClient, WaddleError, WaddleLinkPreviewLookup,
    WaddleLinkPreviewLookupStatus, WaddleMdsDisplayedEntry, WaddlePinEntry,
    WaddleSendMessageOutcome, WaddleSendOptions,
};

// ── FFI → wire mappings and stanza factories ────────────────────────────────
//
// Pure functions between the FFI argument shapes and the shared
// builders. The exported methods call these; the per-XEP test suite
// asserts their output against the XEP wire shapes, so the exact
// stanzas the FFI emits are pinned without a live connection.

/// Direct chat versus multi-user chat for a messaging verb.
///
/// `Muc` selects `type='groupchat'` and requires a bare room JID.
/// `Direct` selects `type='chat'` and accepts a bare or full JID.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaddleMessageAudience {
    /// One-to-one chat (`type='chat'`).
    Direct,
    /// Multi-user chat (`type='groupchat'`).
    Muc,
}

impl WaddleMessageAudience {
    pub(crate) fn is_muc(self) -> bool {
        matches!(self, Self::Muc)
    }
}

/// RFC 6121 message `type` for the DM/MUC split every verb shares.
pub(crate) fn verb_message_type(audience: WaddleMessageAudience) -> &'static str {
    if audience.is_muc() {
        "groupchat"
    } else {
        "chat"
    }
}

/// XEP-0085 wire element name of a typed chat state. Inverse of the
/// inbound `chat_state_to_ffi` mapping in `convert.rs`.
pub(crate) fn chat_state_wire_name(state: WaddleChatState) -> &'static str {
    match state {
        WaddleChatState::Active => "active",
        WaddleChatState::Composing => "composing",
        WaddleChatState::Paused => "paused",
        WaddleChatState::Inactive => "inactive",
        WaddleChatState::Gone => "gone",
    }
}

/// XEP-0444 §3 reactions message targeting `target_stanza_id`.
pub(crate) fn reaction_stanza(
    to: &Jid,
    target_stanza_id: &str,
    emojis: &[String],
    audience: WaddleMessageAudience,
) -> Element {
    build_reaction_message(
        to.as_str(),
        verb_message_type(audience),
        target_stanza_id,
        emojis,
        None,
    )
}

/// XEP-0308 correction: a fresh message body carrying
/// `<replace id='…'/>` for the message being corrected.
pub(crate) fn correction_stanza(
    to: &Jid,
    new_body: &str,
    target_id: &str,
    audience: WaddleMessageAudience,
    options: &SendMessageOptions,
) -> ClientResult<(StanzaId, Element)> {
    build_correction_message(
        to.as_str(),
        verb_message_type(audience),
        new_body,
        target_id,
        options,
    )
}

/// XEP-0425 §4 moderation IQ addressed to the room. Moderation is
/// MUC-only by definition, so there is no DM variant.
pub(crate) fn moderation_iq(
    room: &BareJid,
    target_stanza_id: &str,
    reason: Option<&str>,
) -> Element {
    build_moderation_message(room.as_str(), "groupchat", target_stanza_id, reason)
}

/// XEP-0490 §3 publish IQ with the spec-mandated publish-options.
pub(crate) fn mds_publish_iq(chat: &Jid, stanza_id: &StanzaId, stanza_id_by: &BareJid) -> Element {
    build_mds_publish_iq(&Uuid::new_v4().to_string(), chat, stanza_id, stanza_id_by)
}

/// Bare account JID used as the XEP-0060 subscriber for the MDS node.
/// The stored config JID is bare by contract, but a resource-carrying
/// value must still subscribe as the bare account, so this parses the
/// general form and strips any resource.
pub(crate) fn account_bare_jid(config_jid: &str) -> Result<BareJid, jid::Error> {
    config_jid.parse::<Jid>().map(|jid| jid.to_bare())
}

/// `urn:waddle:pin:0` room pin request message.
pub(crate) fn pin_room_stanza(room: &BareJid, target_stanza_id: &str) -> Element {
    build_pinned_message(room.as_str(), target_stanza_id)
}

/// `urn:waddle:pin:0` room unpin request message.
pub(crate) fn unpin_room_stanza(room: &BareJid, target_stanza_id: &str) -> Element {
    build_unpinned_message(room.as_str(), target_stanza_id)
}

/// `urn:waddle:pin:0` 1:1 DM pin request message.
pub(crate) fn pin_direct_stanza(peer: &Jid, target_stanza_id: &str) -> Element {
    build_pinned_chat_message(peer.as_str(), target_stanza_id)
}

/// `urn:waddle:pin:0` 1:1 DM unpin request message.
pub(crate) fn unpin_direct_stanza(peer: &Jid, target_stanza_id: &str) -> Element {
    build_unpinned_chat_message(peer.as_str(), target_stanza_id)
}

impl WaddleClient {
    /// Parse the recipient of a DM/MUC verb: rooms must be bare JIDs,
    /// DM peers may be bare or full. Emits a diagnostic and returns
    /// `None` on parse failure, mirroring the other JID helpers.
    fn parse_verb_recipient(
        &self,
        value: &str,
        audience: WaddleMessageAudience,
        op: &'static str,
    ) -> Option<Jid> {
        if audience.is_muc() {
            self.parse_bare_jid(value, op).map(Jid::from)
        } else {
            self.parse_jid(value, op)
        }
    }
}

// ── Exported verbs ───────────────────────────────────────────────────────────

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// XEP-0444: react to the message identified by
    /// `target_stanza_id` with the full desired emoji set. Per §3 the
    /// stanza carries the *complete* reaction state of this user for
    /// that message — send an empty `emojis` to clear all reactions.
    pub async fn send_reaction(
        &self,
        target_jid: String,
        target_stanza_id: String,
        emojis: Vec<String>,
        audience: WaddleMessageAudience,
    ) -> bool {
        let Some(to) = self.parse_verb_recipient(&target_jid, audience, "send_reaction") else {
            return false;
        };
        let stanza = reaction_stanza(&to, &target_stanza_id, &emojis, audience);
        self.send_stanza_or_error(stanza, "send_reaction").await
    }

    /// XEP-0308: replace the body of the message identified by
    /// `target_id` with `new_body`. Returns the outcome of the fresh
    /// send; on success `stanza_id` is the id of the *correction*
    /// message (the wasm client's `send_correction` return value).
    pub async fn send_correction(
        &self,
        peer_jid: String,
        target_id: String,
        new_body: String,
        audience: WaddleMessageAudience,
        options: Option<WaddleSendOptions>,
    ) -> WaddleSendMessageOutcome {
        let Some(to) = self.parse_verb_recipient(&peer_jid, audience, "send_correction") else {
            return WaddleSendMessageOutcome::InvalidRecipient;
        };
        let opts = match options
            .map(|options| self.resolve_send_options(options))
            .transpose()
        {
            Ok(o) => o.unwrap_or_default(),
            Err(e) => {
                self.emit_error(format!("send_correction failed: {e}"));
                return WaddleSendMessageOutcome::InvalidOptions;
            }
        };
        let (stanza_id, stanza) =
            match correction_stanza(&to, &new_body, &target_id, audience, &opts) {
                Ok(built) => built,
                Err(e) => {
                    self.emit_error(format!("send_correction failed: {e}"));
                    return WaddleSendMessageOutcome::Error;
                }
            };
        let Some(handle) = self.clone_handle().await else {
            return WaddleSendMessageOutcome::NotConnected;
        };
        match handle.send_stanza(stanza).await {
            Ok(()) => WaddleSendMessageOutcome::Sent {
                stanza_id: stanza_id.to_string(),
            },
            Err(e) => {
                self.emit_error(format!("send_correction failed: {e}"));
                send_failure_outcome(&e)
            }
        }
    }

    /// XEP-0424: retract the sender's own message identified by
    /// `target_stanza_id`. The stanza carries the §4.2 fallback body
    /// marked with a XEP-0428 `<fallback/>` so supporting receivers
    /// never render it.
    pub async fn send_retraction(
        &self,
        peer_jid: String,
        target_stanza_id: String,
        audience: WaddleMessageAudience,
    ) -> bool {
        let Some(to) = self.parse_verb_recipient(&peer_jid, audience, "send_retraction") else {
            return false;
        };
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        match handle
            .retract_message(
                to.as_str(),
                &target_stanza_id,
                verb_message_type(audience),
                None,
            )
            .await
        {
            Ok(()) => true,
            Err(e) => {
                self.emit_error(format!("send_retraction failed: {e}"));
                false
            }
        }
    }

    /// XEP-0425: ask the room to moderate (retract) the message
    /// identified by `target_stanza_id`. Sent as an IQ to the room;
    /// the server gates on moderator privileges and answers
    /// `<forbidden/>` otherwise, which surfaces here as `false` plus
    /// an `Error` event.
    pub async fn send_moderation(
        &self,
        room_jid: String,
        target_stanza_id: String,
        reason: Option<String>,
    ) -> bool {
        let Some(room) = self.parse_bare_jid(&room_jid, "send_moderation") else {
            return false;
        };
        let iq = moderation_iq(&room, &target_stanza_id, reason.as_deref());
        self.send_iq_or_error(iq, "send_moderation").await
    }

    /// XEP-0085: send a standalone chat state notification
    /// (typing indicator) to a DM peer or room. XEP-0201 §3: when typing
    /// happens inside a thread, `thread_id` (and the nested thread's
    /// `parent_thread_id`) scope the indicator to that thread.
    pub async fn send_chat_state(
        &self,
        peer_jid: String,
        state: WaddleChatState,
        audience: WaddleMessageAudience,
        thread_id: Option<String>,
        parent_thread_id: Option<String>,
    ) -> bool {
        let Some(to) = self.parse_verb_recipient(&peer_jid, audience, "send_chat_state") else {
            return false;
        };
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        let thread = thread_id.filter(|id| !id.is_empty()).map(|id| ThreadRef {
            id,
            parent: parent_thread_id.filter(|parent| !parent.is_empty()),
        });
        match handle
            .send_chat_state(
                to.as_str(),
                chat_state_wire_name(state),
                verb_message_type(audience),
                thread.as_ref(),
            )
            .await
        {
            Ok(()) => true,
            Err(e) => {
                self.emit_error(format!("send_chat_state failed: {e}"));
                false
            }
        }
    }

    /// XEP-0333: send a `<displayed id='…'/>` marker acknowledging
    /// the message identified by `stanza_id` as read.
    pub async fn send_displayed(
        &self,
        peer_jid: String,
        stanza_id: String,
        audience: WaddleMessageAudience,
    ) -> bool {
        let Some(to) = self.parse_verb_recipient(&peer_jid, audience, "send_displayed") else {
            return false;
        };
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        match handle
            .send_displayed_marker(to.as_str(), &stanza_id, verb_message_type(audience), None)
            .await
        {
            Ok(()) => true,
            Err(e) => {
                self.emit_error(format!("send_displayed failed: {e}"));
                false
            }
        }
    }

    /// XEP-0490 §3: publish the latest displayed marker for `chat_jid`
    /// to the user's own MDS PEP node. `chat_jid` (the PEP item id) is
    /// the chat's JID — bare DM contact, bare MUC room, or full MUC
    /// occupant for a private message. `stanza_id` is the XEP-0359 id
    /// of the displayed message and `stanza_id_by` its resource-less
    /// assigning authority. Carries the spec-mandated publish-options
    /// as preconditions.
    pub async fn publish_mds_displayed(
        &self,
        chat_jid: String,
        stanza_id: String,
        stanza_id_by: String,
    ) -> bool {
        let Some(chat) = self.parse_jid(&chat_jid, "publish_mds_displayed") else {
            return false;
        };
        let stanza_id = match StanzaId::try_new(stanza_id) {
            Ok(id) => id,
            Err(e) => {
                self.emit_error(format!(
                    "publish_mds_displayed failed: invalid stanza id: {e}"
                ));
                return false;
            }
        };
        let Some(by) = self.parse_bare_jid(&stanza_id_by, "publish_mds_displayed") else {
            return false;
        };
        let iq = mds_publish_iq(&chat, &stanza_id, &by);
        self.send_iq_or_error(iq, "publish_mds_displayed").await
    }

    /// XEP-0490 §3.1 catch-up: retrieve every item from the user's own
    /// `urn:xmpp:mds:displayed:0` PEP node. An `item-not-found` reply
    /// (no node published yet) is the normal first-run state and
    /// returns an empty list rather than an error.
    pub async fn fetch_mds_displayed(&self) -> Result<Vec<WaddleMdsDisplayedEntry>, WaddleError> {
        let Some(handle) = self.clone_handle().await else {
            return Err(WaddleError::NotConnected);
        };
        let iq = build_mds_catchup_iq(&Uuid::new_v4().to_string());
        match send_iq_with_timeout(&handle, iq).await {
            Ok(result) => Ok(parse_mds_catchup_result(&result)
                .into_iter()
                .map(mds_catchup_entry_to_ffi)
                .collect()),
            Err(ClientError::StanzaError(err))
                if err.condition == STANZA_CONDITION_ITEM_NOT_FOUND =>
            {
                Ok(Vec::new())
            }
            Err(e) => Err(client_error_to_waddle(&e)),
        }
    }

    /// XEP-0060 explicit subscribe to the user's own MDS node — the
    /// fallback path for receiving `+notify` events when this client's
    /// presence does not yet carry XEP-0115 caps. The subscriber JID
    /// is the bare account JID.
    pub async fn subscribe_mds_displayed(&self) -> bool {
        let bare = match account_bare_jid(&self.config.jid) {
            Ok(jid) => jid,
            Err(e) => {
                self.emit_error(format!(
                    "subscribe_mds_displayed failed: invalid account JID: {e}"
                ));
                return false;
            }
        };
        let iq = build_mds_subscribe_iq(&Uuid::new_v4().to_string(), bare.as_str());
        self.send_iq_or_error(iq, "subscribe_mds_displayed").await
    }

    /// XEP-0490 §3 precondition probe: whether the account server
    /// advertises `http://jabber.org/protocol/pubsub#publish-options`
    /// on disco#info. Publishing MDS markers without it risks a node
    /// with wrong access-model defaults; callers should check once per
    /// session before the first publish (wasm client parity).
    pub async fn supports_mds_publish_options(&self) -> bool {
        let Some(handle) = self.clone_handle().await else {
            return false;
        };
        let domain = jid_domain(&self.config.jid);
        match handle.discover_info(domain, None).await {
            Ok(info) => info.has_feature(NS_PUBSUB_PUBLISH_OPTIONS_FEATURE),
            Err(e) => {
                self.emit_error(format!("supports_mds_publish_options failed: {e}"));
                false
            }
        }
    }

    /// `urn:waddle:pin:0`: fetch the current pinned-messages list for
    /// a MUC room. Empty when the room has no pins. The server gates
    /// on room occupancy; a non-occupant caller receives a
    /// `forbidden` stanza error.
    pub async fn fetch_room_pins(
        &self,
        room_jid: String,
    ) -> Result<Vec<WaddlePinEntry>, WaddleError> {
        let room = room_jid
            .parse::<BareJid>()
            .map_err(|_| WaddleError::InvalidJid)?;
        let Some(handle) = self.clone_handle().await else {
            return Err(WaddleError::NotConnected);
        };
        let iq = build_pin_list_iq(room.as_str());
        match send_iq_with_timeout(&handle, iq).await {
            Ok(result) => Ok(parse_pin_list_response(&result)
                .into_iter()
                .map(pin_entry_to_ffi)
                .collect()),
            Err(e) => Err(client_error_to_waddle(&e)),
        }
    }

    /// `urn:waddle:link-preview:0`: resolve a composer URL into a
    /// send-time preview token scoped to the conversation
    /// `scope_jid` (DM peer or room bare JID). URLs that are not
    /// HTTPS with a dotted hostname report `Unsupported` without
    /// touching the wire (web `firstEligibleHttpsUrl` parity); a
    /// malformed or non-matching response reports `Failed`.
    pub async fn lookup_link_preview(
        &self,
        url: String,
        scope_jid: String,
    ) -> Result<WaddleLinkPreviewLookup, WaddleError> {
        let scope = scope_jid
            .parse::<BareJid>()
            .map_err(|_| WaddleError::InvalidJid)?;
        let Some(parsed_url) = eligible_preview_url(&url) else {
            return Ok(lookup_status_only(
                WaddleLinkPreviewLookupStatus::Unsupported,
            ));
        };
        let Some(handle) = self.clone_handle().await else {
            return Err(WaddleError::NotConnected);
        };
        let iq = build_link_preview_lookup_iq(&parsed_url, &scope);
        match send_iq_with_timeout(&handle, iq).await {
            Ok(result) => Ok(link_preview_lookup_to_ffi(
                parse_link_preview_lookup_response(&result, &parsed_url),
            )),
            Err(e) => Err(client_error_to_waddle(&e)),
        }
    }

    /// `urn:waddle:pin:0`: pin the room message identified by the
    /// XEP-0359 `by=room` stanza-id. The server gates on Owner/Admin
    /// affiliation; a non-admin sender receives a `forbidden` error
    /// via the inbound message stream.
    pub async fn pin_message(&self, room_jid: String, target_stanza_id: String) -> bool {
        let Some(room) = self.parse_bare_jid(&room_jid, "pin_message") else {
            return false;
        };
        let stanza = pin_room_stanza(&room, &target_stanza_id);
        self.send_stanza_or_error(stanza, "pin_message").await
    }

    /// `urn:waddle:pin:0`: unpin a room message. Same authorization
    /// rules as [`Self::pin_message`].
    pub async fn unpin_message(&self, room_jid: String, target_stanza_id: String) -> bool {
        let Some(room) = self.parse_bare_jid(&room_jid, "unpin_message") else {
            return false;
        };
        let stanza = unpin_room_stanza(&room, &target_stanza_id);
        self.send_stanza_or_error(stanza, "unpin_message").await
    }

    /// `urn:waddle:pin:0`: pin a message in a 1:1 DM conversation.
    pub async fn pin_direct_message(&self, peer_jid: String, target_stanza_id: String) -> bool {
        let Some(peer) = self.parse_jid(&peer_jid, "pin_direct_message") else {
            return false;
        };
        let stanza = pin_direct_stanza(&peer, &target_stanza_id);
        self.send_stanza_or_error(stanza, "pin_direct_message")
            .await
    }

    /// `urn:waddle:pin:0`: unpin a message in a 1:1 DM conversation.
    pub async fn unpin_direct_message(&self, peer_jid: String, target_stanza_id: String) -> bool {
        let Some(peer) = self.parse_jid(&peer_jid, "unpin_direct_message") else {
            return false;
        };
        let stanza = unpin_direct_stanza(&peer, &target_stanza_id);
        self.send_stanza_or_error(stanza, "unpin_direct_message")
            .await
    }
}

// A ready discovery reply and the following publish may run in one poll.
// Check again between requests, before handing each one to the driver.
impl<C: CommandDriver> CommandDriver for LiveSession<C> {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        // Retirement also fences an IQ that is queued but not yet sent.
        let retired = self.retired.subscribe();
        let mut send = std::pin::pin!(self.driver.send_iq_unless_retired(iq, retired));
        std::future::poll_fn(|cx| {
            // The native driver may enqueue on any poll. Keep retirement
            // outside this synchronous handoff, including after backpressure.
            // Never hold the guard while waiting for capacity or a reply.
            let Ok(_admission) = self.admission.try_read() else {
                return Poll::Ready(Err(ClientError::Disconnected));
            };
            if *self.retired.borrow() {
                return Poll::Ready(Err(ClientError::Disconnected));
            }
            send.as_mut().poll(cx)
        })
        .await
    }
}

/// Serialize whole-item replacements per node through discovery and publish.
/// Queue time counts against the same two-IQ budget as an idle session.
pub(super) async fn publish_ordered_private_pep<C: CommandDriver>(
    session: &LiveSession<C>,
    writes: &Mutex<()>,
    account: &BareJid,
    build: impl FnOnce() -> Element,
) -> Result<(), WaddleError> {
    let mut retired = session.retired.subscribe();
    let publish = async {
        let _turn = writes.lock().await;
        let iq = build();
        publish_private_pep(session, account, iq).await
    };
    // Prefer cancellation even if channel capacity becomes available on
    // the same poll. Cancellation drops the send future and the queue guard.
    tokio::select! {
        biased;
        _ = retired.wait_for(|retired| *retired) => Err(WaddleError::NotConnected),
        result = tokio::time::timeout(IQ_TIMEOUT * 2, publish) => {
            result.map_err(|_| WaddleError::Timeout)?
        }
    }
}

/// Publish private PEP data (status preference, story reads), but only where
/// the account's server honours `pubsub#publish-options`: otherwise the node
/// can be created with the PEP default `presence` access and leak to
/// contacts (XEP-0163 §5 makes `presence` the PEP default; XEP-0223 §6
/// forbids storing private data without publish-options). The status
/// preference and story-read verbs publish through this function; their
/// tests drive the `_with` bodies they delegate to against a recording
/// driver.
///
/// The probe goes to the account's server, as XEP-0223 §5 requires. Fails
/// with `feature-not-implemented` when the server does not advertise both,
/// with `MalformedResponse` when its answer cannot be read, and with the
/// transport error when the probe fails. Nothing is cached, so a reconnect to
/// another server is re-checked.
pub(crate) async fn publish_private_pep<C: CommandDriver>(
    driver: &C,
    account: &BareJid,
    iq: Element,
) -> Result<(), WaddleError> {
    let server = account.domain().as_str();
    let probe = send_iq_with_timeout(driver, build_disco_info_iq(server, None))
        .await
        .map_err(|e| client_error_to_waddle(&e))
        .and_then(|reply| {
            parse_disco_info_result(&reply, server).ok_or(WaddleError::MalformedResponse)
        });
    publish_options_gate(probe)?;
    send_iq_with_timeout(driver, iq)
        .await
        .map(|_| ())
        .map_err(|e| client_error_to_waddle(&e))
}

/// Whether the probe's answer allows a private publish.
fn publish_options_gate(probe: Result<DiscoInfoResult, WaddleError>) -> Result<(), WaddleError> {
    let info = probe?;
    // XEP-0223 §5: both PEP (the pubsub/pep identity) and publish-options.
    if info_advertises_private_storage(&info) {
        Ok(())
    } else {
        Err(private_storage_refused())
    }
}

/// The refusal for a server that does not advertise PEP with publish-options.
pub(crate) fn private_storage_refused() -> WaddleError {
    WaddleError::Stanza {
        condition: "feature-not-implemented".to_owned(),
        text: Some("server does not advertise PEP with pubsub#publish-options".to_owned()),
    }
}

/// Refuse unless the account's server advertises PEP with publish-options.
/// Used before a verb that joins a room and then saves its bookmark, so a
/// refusal never leaves a room joined but unsaved.
pub(crate) async fn require_private_storage<C: CommandDriver>(
    driver: &C,
) -> Result<(), WaddleError> {
    match account_stores_private_data(driver).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(private_storage_refused()),
        Err(e) => Err(client_error_to_waddle(&e)),
    }
}

#[cfg(test)]
pub(crate) mod publish_options_gate_tests {
    use super::*;

    fn info(features: &[&str]) -> DiscoInfoResult {
        DiscoInfoResult {
            jid: "example.com".to_owned(),
            node: None,
            identities: vec![waddle_xmpp_client::DiscoIdentity {
                category: "pubsub".to_owned(),
                identity_type: "pep".to_owned(),
                name: None,
            }],
            features: features.iter().map(|f| (*f).to_owned()).collect(),
            forms: vec![],
        }
    }

    #[test]
    fn an_advertising_server_is_accepted() {
        assert_eq!(
            publish_options_gate(Ok(info(&[NS_PUBSUB_PUBLISH_OPTIONS_FEATURE]))),
            Ok(())
        );
    }

    #[test]
    fn a_server_without_the_feature_is_refused() {
        assert_eq!(
            publish_options_gate(Ok(info(&["urn:xmpp:mam:2"]))),
            Err(WaddleError::Stanza {
                condition: "feature-not-implemented".to_owned(),
                text: Some("server does not advertise PEP with pubsub#publish-options".to_owned()),
            })
        );
    }

    #[test]
    fn a_server_without_the_pep_identity_is_refused() {
        let mut no_pep = info(&[NS_PUBSUB_PUBLISH_OPTIONS_FEATURE]);
        no_pep.identities.clear();
        assert_eq!(
            publish_options_gate(Ok(no_pep)),
            Err(WaddleError::Stanza {
                condition: "feature-not-implemented".to_owned(),
                text: Some("server does not advertise PEP with pubsub#publish-options".to_owned()),
            })
        );
    }

    /// A probe that fails must not read as support: the publish is refused
    /// and the caller sees the transport error.
    #[test]
    fn a_failed_probe_refuses_the_publish() {
        assert_eq!(
            publish_options_gate(Err(WaddleError::NotConnected)),
            Err(WaddleError::NotConnected)
        );
    }

    /// Records every IQ the code sends, answering the disco#info probe from
    /// `probe` and acknowledging everything else.
    pub(crate) struct RecordingDriver {
        /// `None` is a probe that fails.
        probe: Option<DiscoInfoResult>,
        sent: std::sync::Mutex<Vec<Element>>,
    }

    impl RecordingDriver {
        pub(crate) fn new(probe: Option<DiscoInfoResult>) -> Self {
            Self {
                probe,
                sent: std::sync::Mutex::default(),
            }
        }

        pub(crate) fn sent(&self) -> Vec<Element> {
            self.sent.lock().unwrap().clone()
        }
    }

    const DISCO_INFO_NS: &str = "http://jabber.org/protocol/disco#info";

    impl CommandDriver for RecordingDriver {
        async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
            self.sent.lock().unwrap().push(iq.clone());
            if iq.get_child("query", DISCO_INFO_NS).is_some() {
                let info = self.probe.as_ref().ok_or(ClientError::Disconnected)?;
                let mut query = Element::builder("query", DISCO_INFO_NS);
                for identity in &info.identities {
                    query = query.append(
                        Element::builder("identity", DISCO_INFO_NS)
                            .attr(
                                minidom::rxml::xml_ncname!("category").to_owned(),
                                identity.category.as_str(),
                            )
                            .attr(
                                minidom::rxml::xml_ncname!("type").to_owned(),
                                identity.identity_type.as_str(),
                            ),
                    );
                }
                for feature in &info.features {
                    query = query.append(Element::builder("feature", DISCO_INFO_NS).attr(
                        minidom::rxml::xml_ncname!("var").to_owned(),
                        feature.as_str(),
                    ));
                }
                return Ok(Element::builder("iq", "jabber:client")
                    .append(query)
                    .build());
            }
            Ok(Element::builder("iq", "jabber:client").build())
        }
    }

    pub(crate) fn supporting_probe() -> DiscoInfoResult {
        info(&[NS_PUBSUB_PUBLISH_OPTIONS_FEATURE])
    }

    pub(crate) fn unsupporting_probe() -> DiscoInfoResult {
        info(&["urn:xmpp:mam:2"])
    }

    pub(crate) fn account() -> BareJid {
        "alice@example.com".parse().unwrap()
    }

    /// The probe goes to the account's server, as a disco#info `get`, before
    /// the publish.
    pub(crate) fn assert_probed_server_then_published(sent: &[Element], node: &str) {
        assert_eq!(sent.len(), 2, "one probe, one publish");
        assert_eq!(sent[0].attr("type"), Some("get"));
        // XEP-0223 §5: the account owner's server, not the account.
        assert_eq!(sent[0].attr("to"), Some("example.com"));
        assert!(sent[0].get_child("query", DISCO_INFO_NS).is_some());
        assert_eq!(sent[1].attr("type"), Some("set"));
        let pubsub = sent[1]
            .get_child("pubsub", "http://jabber.org/protocol/pubsub")
            .expect("a pubsub publish");
        let publish = pubsub.get_child("publish", "http://jabber.org/protocol/pubsub");
        assert_eq!(publish.and_then(|p| p.attr("node")), Some(node));
        assert!(
            pubsub
                .get_child("publish-options", "http://jabber.org/protocol/pubsub")
                .is_some(),
            "the publish carries its publish-options"
        );
    }

    #[tokio::test]
    async fn a_publish_asks_the_server_first_and_is_sent_where_supported() {
        let driver = RecordingDriver::new(Some(supporting_probe()));
        let publish = waddle_xmpp_client::story_reads::build_story_reads_publish_iq(
            "p1",
            &waddle_xmpp_core::waddle_story_reads::StoryReads::default(),
        );

        publish_private_pep(&driver, &account(), publish)
            .await
            .expect("published");

        assert_probed_server_then_published(
            &driver.sent(),
            waddle_xmpp_core::waddle_story_reads::PEP_NODE_WADDLE_STORY_READS,
        );
    }

    #[tokio::test]
    async fn nothing_is_published_where_publish_options_is_not_advertised() {
        let driver = RecordingDriver::new(Some(unsupporting_probe()));
        let publish = Element::builder("iq", "jabber:client").build();

        let result = publish_private_pep(&driver, &account(), publish).await;

        assert!(matches!(
            result,
            Err(WaddleError::Stanza { ref condition, .. }) if condition == "feature-not-implemented"
        ));
        assert_eq!(driver.sent().len(), 1, "only the probe was sent");
    }

    #[tokio::test]
    async fn nothing_is_published_when_the_probe_fails() {
        let driver = RecordingDriver::new(None);
        let publish = Element::builder("iq", "jabber:client").build();

        let result = publish_private_pep(&driver, &account(), publish).await;

        assert_eq!(result, Err(WaddleError::NotConnected));
        assert_eq!(driver.sent().len(), 1, "only the probe was sent");
    }

    /// Answers every IQ with a result that has no payload.
    struct EmptyReplies(std::sync::atomic::AtomicUsize);

    impl CommandDriver for EmptyReplies {
        async fn send_iq(&self, _iq: Element) -> ClientResult<Element> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Element::builder("iq", "jabber:client").build())
        }
    }

    #[tokio::test]
    async fn an_unreadable_probe_reply_is_not_reported_as_a_refusal() {
        let driver = EmptyReplies(0.into());
        let publish = Element::builder("iq", "jabber:client").build();

        let result = publish_private_pep(&driver, &account(), publish).await;

        assert_eq!(result, Err(WaddleError::MalformedResponse));
        assert_eq!(driver.0.into_inner(), 1, "only the probe was sent");
    }
}
