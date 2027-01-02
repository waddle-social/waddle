use jid::{BareJid, Jid};
use waddle_xmpp_client::avatar::AvatarExt;
use waddle_xmpp_client::discovery::DiscoveryExt;
use waddle_xmpp_client::mam::{ArchivedMessageId, MamExt};
use waddle_xmpp_client::messaging::MessagingExt;
use waddle_xmpp_core::mam::ThreadId;

use crate::boundary_convert::{
    empty_mam_page, empty_topology, jid_domain, mam_page_to_ffi, topology_to_ffi,
    upload_slot_to_ffi,
};

use crate::error::client_error_to_waddle;
use crate::send_outcome::send_failure_outcome;
use crate::{
    WaddleAvatar, WaddleAvatarResult, WaddleClient, WaddleError, WaddleMamPage,
    WaddleSendMessageOutcome, WaddleSendOptions, WaddleTopology, WaddleUploadSlot,
};

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    pub async fn fetch_room_history(
        &self,
        room_jid: String,
        max_messages: u32,
        before_id: Option<String>,
    ) -> WaddleMamPage {
        let Some(handle) = self.clone_handle().await else {
            return empty_mam_page();
        };

        match handle
            .fetch_room_history(&room_jid, max_messages, before_id.as_deref())
            .await
        {
            Ok(page) => mam_page_to_ffi(page),
            Err(e) => {
                self.emit_error(format!("fetch_room_history failed: {e}"));
                empty_mam_page()
            }
        }
    }

    /// One room thread's archived replies, newest page first (`before_id =
    /// None`) or older from an RSM cursor, from the room archive filtered by
    /// the Waddle MAM thread field. Unlike the older history verbs, failures
    /// are typed errors rather than an empty page.
    pub async fn fetch_room_thread_history(
        &self,
        room_jid: String,
        thread_id: String,
        max_messages: u32,
        before_id: Option<String>,
    ) -> Result<WaddleMamPage, WaddleError> {
        let room: BareJid = room_jid.parse().map_err(|_| WaddleError::InvalidJid)?;
        let thread = ThreadId::try_new(thread_id).ok_or(WaddleError::InvalidArgument)?;
        let before = match before_id {
            Some(id) => Some(ArchivedMessageId::try_new(id).ok_or(WaddleError::InvalidArgument)?),
            None => None,
        };
        let Some(handle) = self.clone_handle().await else {
            return Err(WaddleError::NotConnected);
        };
        handle
            .fetch_room_history_by_thread(&room, &thread, max_messages, before.as_ref())
            .await
            .map(mam_page_to_ffi)
            .map_err(|e| client_error_to_waddle(&e))
    }

    pub async fn fetch_dm_history(
        &self,
        peer_jid: String,
        max_messages: u32,
        before_id: Option<String>,
    ) -> WaddleMamPage {
        let Some(handle) = self.clone_handle().await else {
            return empty_mam_page();
        };

        match handle
            .fetch_dm_history(&peer_jid, max_messages, before_id.as_deref())
            .await
        {
            Ok(page) => mam_page_to_ffi(page),
            Err(e) => {
                self.emit_error(format!("fetch_dm_history failed: {e}"));
                empty_mam_page()
            }
        }
    }

    /// Full-text search of a room archive (XEP-0313 extended form field
    /// `{urn:xmpp:fulltext:0}fulltext`). Returns the newest matching page
    /// first; an empty page plus an `Error` event on failure, mirroring
    /// `fetch_room_history`.
    pub async fn search_room_history(
        &self,
        room_jid: String,
        query: String,
        max_messages: u32,
    ) -> WaddleMamPage {
        let Some(handle) = self.clone_handle().await else {
            return empty_mam_page();
        };

        match handle
            .search_room_history(&room_jid, &query, max_messages)
            .await
        {
            Ok(page) => mam_page_to_ffi(page),
            Err(e) => {
                self.emit_error(format!("search_room_history failed: {e}"));
                empty_mam_page()
            }
        }
    }

    /// Full-text search of the account's personal archive, filtered to a
    /// 1:1 peer via the standard `with` field. Returns the newest matching
    /// page first; an empty page plus an `Error` event on failure,
    /// mirroring `fetch_dm_history`.
    pub async fn search_dm_history(
        &self,
        peer_jid: String,
        query: String,
        max_messages: u32,
    ) -> WaddleMamPage {
        let Some(handle) = self.clone_handle().await else {
            return empty_mam_page();
        };

        match handle
            .search_dm_history(&peer_jid, &query, max_messages)
            .await
        {
            Ok(page) => mam_page_to_ffi(page),
            Err(e) => {
                self.emit_error(format!("search_dm_history failed: {e}"));
                empty_mam_page()
            }
        }
    }

    pub async fn send_groupchat_message(
        &self,
        room_jid: String,
        body: String,
        options: Option<WaddleSendOptions>,
    ) -> WaddleSendMessageOutcome {
        let room_jid = match room_jid.parse::<BareJid>() {
            Ok(jid) => jid,
            Err(e) => {
                self.emit_error(format!(
                    "send_groupchat_message failed: invalid room JID: {e}"
                ));
                return WaddleSendMessageOutcome::InvalidRecipient;
            }
        };
        let opts = match options
            .map(|options| self.resolve_send_options(options))
            .transpose()
        {
            Ok(o) => o.unwrap_or_default(),
            Err(e) => {
                self.emit_error(format!("send_groupchat_message failed: {e}"));
                return WaddleSendMessageOutcome::InvalidOptions;
            }
        };
        let Some(handle) = self.clone_handle().await else {
            return WaddleSendMessageOutcome::NotConnected;
        };

        match handle
            .send_groupchat_message(room_jid.as_str(), &body, &opts)
            .await
        {
            Ok(stanza_id) => WaddleSendMessageOutcome::Sent {
                stanza_id: stanza_id.to_string(),
            },
            Err(e) => {
                self.emit_error(format!("send_groupchat_message failed: {e}"));
                send_failure_outcome(&e)
            }
        }
    }

    pub async fn send_chat_message(
        &self,
        peer_jid: String,
        body: String,
        options: Option<WaddleSendOptions>,
    ) -> WaddleSendMessageOutcome {
        let peer_jid = match peer_jid.parse::<Jid>() {
            Ok(jid) => jid,
            Err(e) => {
                self.emit_error(format!("send_chat_message failed: invalid peer JID: {e}"));
                return WaddleSendMessageOutcome::InvalidRecipient;
            }
        };
        let opts = match options
            .map(|options| self.resolve_send_options(options))
            .transpose()
        {
            Ok(o) => o.unwrap_or_default(),
            Err(e) => {
                self.emit_error(format!("send_chat_message failed: {e}"));
                return WaddleSendMessageOutcome::InvalidOptions;
            }
        };
        let Some(handle) = self.clone_handle().await else {
            return WaddleSendMessageOutcome::NotConnected;
        };

        match handle
            .send_chat_message(peer_jid.as_str(), &body, &opts)
            .await
        {
            Ok(stanza_id) => WaddleSendMessageOutcome::Sent {
                stanza_id: stanza_id.to_string(),
            },
            Err(e) => {
                self.emit_error(format!("send_chat_message failed: {e}"));
                send_failure_outcome(&e)
            }
        }
    }

    /// Join a room; `password` is the XEP-0045 §7.2.1 room password when
    /// the room requires one.
    #[uniffi::method(default(password = None))]
    pub async fn join_room(&self, room_jid: String, nick: String, password: Option<String>) {
        let Some(handle) = self.clone_handle().await else {
            return;
        };

        if let Err(e) = handle
            .join_room(&room_jid, &nick, password.as_deref())
            .await
        {
            self.emit_error(format!("join_room failed: {e}"));
        }
    }

    pub async fn leave_room(&self, room_jid: String, nick: String) {
        let Some(handle) = self.clone_handle().await else {
            return;
        };

        if let Err(e) = handle.leave_room(&room_jid, &nick).await {
            self.emit_error(format!("leave_room failed: {e}"));
        }
    }

    pub async fn discover_topology(&self) -> WaddleTopology {
        let Some(handle) = self.clone_handle().await else {
            return empty_topology();
        };
        let server_domain = jid_domain(&self.config.jid);

        match handle.discover_topology(server_domain).await {
            Ok(topology) => topology_to_ffi(topology),
            Err(e) => {
                self.emit_error(format!(
                    "discover_topology failed: server_domain={server_domain} error={e}"
                ));
                empty_topology()
            }
        }
    }

    /// Who may pin in `room_jid`, read again from its disco#info (the room
    /// metadata form every occupant can read). For a room's XEP-0045
    /// §10.2.1 configuration-change notice. `Ok(None)`: the room did not
    /// say. `Err`: the lookup failed.
    pub async fn room_pin_permission(
        &self,
        room_jid: String,
    ) -> Result<Option<crate::WaddlePinPermission>, WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let info = handle
            .discover_info(room.as_str(), None)
            .await
            .map_err(|e| client_error_to_waddle(&e))?;
        Ok(info
            .pin_permission()
            .and_then(crate::room_admin::pin_permission_to_ffi))
    }

    /// Who waits before joining the calls of `room_jid`, from the same
    /// disco#info, which everybody in the room can read. `Ok(None)`: the
    /// room did not say.
    pub async fn room_waiting_room_level(
        &self,
        room_jid: String,
    ) -> Result<Option<crate::WaddleWaitingRoomLevel>, WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let info = handle
            .discover_info(room.as_str(), None)
            .await
            .map_err(|e| client_error_to_waddle(&e))?;
        Ok(info.waiting_room().map(Into::into))
    }

    /// Whether `room_jid`, a meeting's room, is archived: still readable, but
    /// closed to messages and calls. From the same disco#info; a room that
    /// does not say is open.
    pub async fn room_is_archived(&self, room_jid: String) -> Result<bool, WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let info = handle
            .discover_info(room.as_str(), None)
            .await
            .map_err(|e| client_error_to_waddle(&e))?;
        Ok(info.is_archived())
    }

    pub async fn send_presence(
        &self,
        status: Option<String>,
        show: Option<String>,
        idle_since: Option<String>,
    ) {
        let Some(handle) = self.clone_handle().await else {
            return;
        };

        if let Err(e) = handle
            .send_presence(status.as_deref(), show.as_deref(), idle_since.as_deref())
            .await
        {
            self.emit_error(format!("send_presence failed: {e}"));
        }
    }

    /// Request the XEP-0084 avatar for a user. `known_ids` are item ids
    /// whose bytes the caller already caches: when the advertised
    /// metadata id is among them the data IQ is skipped (§4.2 "MUST NOT
    /// retrieve the image data") and the result carries the id alone.
    ///
    /// `Ok(None)` is a definitive "no readable avatar" (fall back to
    /// initials). `Err` is a failed lookup (not connected, timeout,
    /// transient stanza error): callers keep any avatar they already show.
    pub async fn request_avatar(
        &self,
        jid: String,
        known_ids: Vec<String>,
    ) -> Result<Option<WaddleAvatarResult>, WaddleError> {
        let bare = self.require_bare_jid(&jid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let known_ids: Vec<_> = known_ids
            .into_iter()
            .filter_map(waddle_xmpp_client::AvatarItemId::try_new)
            .collect();
        let fetch = handle
            .request_avatar(&bare, &known_ids)
            .await
            .map_err(|e| client_error_to_waddle(&e))?;
        Ok(fetch.map(|fetch| WaddleAvatarResult {
            id: fetch.id.to_string(),
            avatar: fetch.avatar.map(|avatar| WaddleAvatar {
                jid: avatar.jid.to_string(),
                id: avatar.id.to_string(),
                mime_type: avatar.mime_type,
                data: avatar.data,
            }),
        }))
    }

    pub async fn discover_upload_service(&self) -> Option<String> {
        let handle = self.clone_handle().await?;

        match handle
            .discover_upload_service(jid_domain(&self.config.jid))
            .await
        {
            Ok(service_jid) => service_jid,
            Err(e) => {
                self.emit_error(format!("discover_upload_service failed: {e}"));
                None
            }
        }
    }

    pub async fn request_upload_slot(
        &self,
        service_jid: String,
        filename: String,
        size: u64,
        content_type: String,
    ) -> Option<WaddleUploadSlot> {
        let handle = self.clone_handle().await?;

        match handle
            .request_upload_slot(&service_jid, &filename, size, &content_type)
            .await
        {
            Ok(slot) => Some(upload_slot_to_ffi(slot)),
            Err(e) => {
                self.emit_error(format!("request_upload_slot failed: {e}"));
                None
            }
        }
    }
}
