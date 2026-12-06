//! Native client message, presence, and room-join operations.

use minidom::Element;

use crate::client::ClientHandle;
use crate::error::ClientResult;
use crate::request::StanzaId;

use super::builders::{
    build_chat_state_message, build_displayed_message, build_muc_join_presence_with_password,
    build_outbound_message, build_retraction_message,
};
use super::namespaces::NS_CLIENT;
use super::types::SendMessageOptions;
use crate::xep::thread::ThreadRef;
use waddle_xmpp_core::CoreError;

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
/// Native client operations for messages, presence, and MUC occupancy.
pub trait MessagingExt {
    /// Queue a MUC join presence addressed to the room and nickname, with the
    /// XEP-0045 §7.2.1 password when the room requires one.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed, or a bad-request error if `room_jid` or `nick` is not a valid room address.
    fn join_room<'a>(
        &'a self,
        room_jid: &'a str,
        nick: &'a str,
        password: Option<&'a str>,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
    /// Queue unavailable presence for the room occupant.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    fn leave_room<'a>(
        &'a self,
        room_jid: &'a str,
        nick: &'a str,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
    /// Queue a groupchat message and return its stable stanza identifier.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed. Also propagates file-sharing validation errors for encrypted attachments without plaintext hashes or ciphertext sources.
    fn send_groupchat_message<'a>(
        &'a self,
        room_jid: &'a str,
        body: &'a str,
        options: &'a SendMessageOptions,
    ) -> impl std::future::Future<Output = ClientResult<StanzaId>> + Send + 'a;
    /// Queue a direct chat message and return its stable stanza identifier.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed. Also propagates file-sharing validation errors for encrypted attachments without plaintext hashes or ciphertext sources.
    fn send_chat_message<'a>(
        &'a self,
        peer_jid: &'a str,
        body: &'a str,
        options: &'a SendMessageOptions,
    ) -> impl std::future::Future<Output = ClientResult<StanzaId>> + Send + 'a;
    /// Queue availability with optional status, show, and idle timestamp; unrecognized show and idle values are omitted.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    fn send_presence<'a>(
        &'a self,
        status: Option<&'a str>,
        show: Option<&'a str>,
        idle_since: Option<&'a str>,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
    /// Queue an XEP-0085 chat-state notification, optionally scoped to a thread.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed. Returns a bad-request error for unsupported chat-state tokens.
    fn send_chat_state<'a>(
        &'a self,
        jid: &'a str,
        state: &'a str,
        message_type: &'a str,
        thread: Option<&'a ThreadRef>,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
    /// Queue an XEP-0333 displayed marker for a previously received message.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    fn send_displayed_marker<'a>(
        &'a self,
        jid: &'a str,
        message_id: &'a str,
        message_type: &'a str,
        thread: Option<&'a ThreadRef>,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
    /// Queue an XEP-0424 retraction targeting a previously sent message.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    fn retract_message<'a>(
        &'a self,
        jid: &'a str,
        message_id: &'a str,
        message_type: &'a str,
        thread: Option<&'a ThreadRef>,
    ) -> impl std::future::Future<Output = ClientResult<()>> + Send + 'a;
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl MessagingExt for ClientHandle {
    async fn join_room(
        &self,
        room_jid: &str,
        nick: &str,
        password: Option<&str>,
    ) -> ClientResult<()> {
        let room: jid::BareJid = room_jid.parse().map_err(|err| {
            CoreError::bad_request(Some(format!("invalid room JID {room_jid:?}: {err}")))
        })?;
        self.send_stanza(build_muc_join_presence_with_password(
            &room, nick, password,
        )?)
        .await
    }

    async fn leave_room(&self, room_jid: &str, nick: &str) -> ClientResult<()> {
        let to = format!("{}/{}", room_jid, nick);
        let stanza = Element::builder("presence", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), to.as_str())
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "unavailable")
            .build();
        self.send_stanza(stanza).await
    }

    async fn send_groupchat_message(
        &self,
        room_jid: &str,
        body: &str,
        options: &SendMessageOptions,
    ) -> ClientResult<StanzaId> {
        let (stanza_id, stanza) = build_outbound_message(room_jid, "groupchat", body, options)?;
        self.send_stanza(stanza).await?;
        Ok(stanza_id)
    }

    async fn send_chat_message(
        &self,
        peer_jid: &str,
        body: &str,
        options: &SendMessageOptions,
    ) -> ClientResult<StanzaId> {
        let (stanza_id, stanza) = build_outbound_message(peer_jid, "chat", body, options)?;
        self.send_stanza(stanza).await?;
        Ok(stanza_id)
    }

    async fn send_presence(
        &self,
        status: Option<&str>,
        show: Option<&str>,
        idle_since: Option<&str>,
    ) -> ClientResult<()> {
        // Parse the untyped xs:dateTime once at this boundary (typed-payloads
        // rule); an unparseable value degrades to "no idle" rather than wire junk.
        let presence = super::presence::build_presence_stanza(
            status,
            show.and_then(super::presence::parse_show),
            idle_since.and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok()),
        );
        self.send_stanza(presence.into()).await
    }

    async fn send_chat_state(
        &self,
        jid: &str,
        state: &str,
        message_type: &str,
        thread: Option<&ThreadRef>,
    ) -> ClientResult<()> {
        let stanza = build_chat_state_message(jid, state, message_type, thread)?;
        self.send_stanza(stanza).await
    }

    async fn send_displayed_marker(
        &self,
        jid: &str,
        message_id: &str,
        message_type: &str,
        thread: Option<&ThreadRef>,
    ) -> ClientResult<()> {
        let stanza = build_displayed_message(jid, message_id, message_type, thread);
        self.send_stanza(stanza).await
    }

    async fn retract_message(
        &self,
        jid: &str,
        message_id: &str,
        message_type: &str,
        thread: Option<&ThreadRef>,
    ) -> ClientResult<()> {
        let stanza = build_retraction_message(jid, message_type, message_id, thread);
        self.send_stanza(stanza).await
    }
}
