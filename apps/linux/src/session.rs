//! One signed-in account's XMPP session.
//!
//! The protocol work is the same `WaddleClient` facade the Android and
//! Apple apps call through UniFFI; Linux links it as Rust. Its events are
//! forwarded to the GTK main loop over a channel. Conversations are kept in
//! `waddle-client-session` stores (ADR-0019), so this module only adapts
//! wire records to the core's inputs; it keeps no client state of its own.
//!
//! Ids follow the web client's rules. In a room, replies, reactions and
//! retractions reference the room's XEP-0359 stanza id, trusted only when
//! its `by` is the room. In a DM they reference the sender's origin id or
//! `@id`. Corrections reference the sender's origin id or `@id` in both.
//!
//! Reconnection is decided by `reconnect.rs`, the Linux-local stand-in for
//! the shared `ConnectionController` ADR-0019 names (it does not exist in
//! `waddle-client-session` yet).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::DateTime;
use jid::{BareJid, Jid};
use waddle_client_session::{
    strip_fallback, Attachment, Encryption, IncomingMessage, ReactionUpdate, ReplyTo,
};
use waddle_xmpp_client_ffi::{
    WaddleAdhocAction, WaddleArchivedMessage, WaddleBookmarkItem, WaddleBroadcastSpan,
    WaddleCarbonDirection, WaddleChannel, WaddleClient, WaddleClientEvent, WaddleConfig,
    WaddleDmBookmarkItem, WaddleEncryptedFile, WaddleEncryptedFileHash, WaddleEventListener,
    WaddleExtensionCommand, WaddleExtensionCommandResult, WaddleExtensionFormField,
    WaddleFallbackRange, WaddleInboxEntry, WaddleInboxMessageContent, WaddleInboxReadFilter,
    WaddleMarkupSpan, WaddleMentionDirectory, WaddleMentionTarget, WaddleMessage,
    WaddleMessageAudience, WaddleMucPresenceErrorKind, WaddlePresence, WaddleReference,
    WaddleReplyTarget, WaddleSendMessageOutcome, WaddleSendOptions, WaddleSharedFile,
    WaddleStanzaId, WaddleStatusPreference, WaddleStickerHash, WaddleStickerRef, WaddleTopology,
    WaddleUserSearchEntry,
};
use waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri;

use crate::attachments::{self, TransferError};
use crate::auth::store::StoredAccount;
use crate::call::CallEvent;
use crate::composer::Mentionable;
use crate::judgments;
use crate::markup::{self, Span};
use crate::media_index::{self, MessageMedia};
use crate::notify::{self, NotifyMode, Stored};
use crate::runtime;
use crate::session_calls;
use crate::threads::{self, Thread};

const PAGE_SIZE: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Room,
    Direct,
}

impl Kind {
    fn audience(self) -> WaddleMessageAudience {
        match self {
            Self::Room => WaddleMessageAudience::Muc,
            Self::Direct => WaddleMessageAudience::Direct,
        }
    }
}

/// What kind of room a [`Kind::Room`] conversation is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Flavor {
    #[default]
    Plain,
    /// A forum room (`{urn:waddle:roomconfig}forum`).
    Forum,
    /// A group DM: a hidden members-only room, listed with the DMs.
    Group,
}

/// A room or DM in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Room bare JID, or the DM peer's bare JID.
    pub jid: String,
    pub name: String,
    pub kind: Kind,
    pub autojoin: bool,
    pub flavor: Flavor,
    /// The selected XEP-0201 thread, or the room/DM's main timeline.
    pub thread: Option<Thread>,
}

impl Conversation {
    pub fn key(&self) -> String {
        threads::conversation_key(&self.jid, self.thread.as_ref())
    }
}

/// One archive message, with its routing metadata kept outside the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryMessage {
    pub thread: Option<Thread>,
    pub message: IncomingMessage,
}

/// The cursor belongs to the archive query, even when filtering a page
/// for a thread leaves no visible messages.
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    pub first_id: Option<String>,
    pub complete: bool,
}

/// What the UI hears from the session.
pub enum SessionEvent {
    Connected,
    Disconnected,
    AuthenticationFailed,
    Message(Box<WaddleMessage>),
    Inbox(WaddleInboxEntry),
    DeliveryAcked(String),
    DeliveryFailed(String),
    Presence(Box<WaddlePresence>),
    /// XEP-0084 `+notify`: someone's avatar changed (none: removed).
    AvatarChanged {
        jid: String,
        avatar_id: Option<String>,
    },
    /// Another device of the account picked a status (ADR-010).
    StatusPreference(WaddleStatusPreference),
    Rejected {
        id: String,
        from: String,
        to: Option<String>,
        /// The server's own reason (stanza error text, else the condition).
        reason: Option<String>,
    },
    /// A XEP-0353 invitation or XEP-0166 session event for the call slot.
    Call(Box<CallEvent>),
    /// A Space this account follows on another server added, removed or
    /// renamed a room.
    RemoteSpace {
        space: crate::remote_servers::SpaceKey,
        event: crate::remote_servers::SpaceEvent,
    },
}

/// Who this account is in conversations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Me {
    pub bare: BareJid,
    /// Room nick and display name.
    pub nick: String,
}

/// A live message placed in its conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrival {
    pub conversation: String,
    pub kind: Kind,
    pub message: IncomingMessage,
    pub thread: Option<Thread>,
    /// XEP-0372 mention of this account or the whole room.
    pub mentions_me: bool,
    /// XEP-0203: the server held it while this client was away. The
    /// inbox's unread count already includes it, and it is not news.
    pub delayed: bool,
}

/// The avatar and banner URLs each of the account's own Spaces published,
/// by the Space's name.
#[derive(Default)]
pub struct SpaceImages {
    pub avatars: std::collections::HashMap<String, String>,
    pub banners: std::collections::HashMap<String, String>,
}

/// A file the user is sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub name: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// An uploaded file: what the message carries, and the core's view of it.
#[derive(Clone)]
pub struct Uploaded {
    pub wire: WaddleSharedFile,
    pub attachment: Attachment,
}

/// Quoting a message in a reply (XEP-0461).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// The quoted message's reference id.
    pub id: String,
    pub sender: String,
    /// The quoted message is the user's own.
    pub own: bool,
    pub text: String,
}

/// A message to send.
pub struct Draft {
    pub body: String,
    /// XEP-0359 origin id, which the local echo is keyed by.
    pub origin_id: String,
    /// Quoting a message in a reply (XEP-0461).
    pub quote: Option<Quote>,
    /// Uploaded files (XEP-0447).
    pub files: Vec<WaddleSharedFile>,
    /// Whom the body's typed `@nick`s may mention (XEP-0372).
    pub mentionable: Vec<Mentionable>,
    /// XEP-0394 spans over `body`, before any reply quote is prepended.
    pub markup: Vec<Span>,
    pub thread: Option<Thread>,
    /// XEP-0449: the pack this sticker is from; `files` holds its picture
    /// and `body` its text.
    pub sticker: Option<WaddleStickerRef>,
}

struct Forwarder(async_channel::Sender<SessionEvent>);

impl WaddleEventListener for Forwarder {
    fn on_event(&self, event: WaddleClientEvent) {
        let forwarded = match event {
            WaddleClientEvent::Connected => SessionEvent::Connected,
            WaddleClientEvent::Disconnected => SessionEvent::Disconnected,
            WaddleClientEvent::AuthenticationFailed { .. } => SessionEvent::AuthenticationFailed,
            WaddleClientEvent::Message { message } => SessionEvent::Message(Box::new(message)),
            WaddleClientEvent::InboxPush { entry } => SessionEvent::Inbox(entry),
            WaddleClientEvent::DeliveryAcked { stanza_id } => {
                SessionEvent::DeliveryAcked(stanza_id)
            }
            WaddleClientEvent::DeliveryFailed { stanza_id } => {
                SessionEvent::DeliveryFailed(stanza_id)
            }
            WaddleClientEvent::Presence { presence } => {
                // Update refusals change neither the roster nor a pending join.
                if presence.muc_error_kind == Some(WaddleMucPresenceErrorKind::Update) {
                    return;
                }
                SessionEvent::Presence(Box::new(presence))
            }
            WaddleClientEvent::AvatarChanged { jid, avatar_id } => SessionEvent::AvatarChanged {
                jid: jid.to_string(),
                avatar_id,
            },
            WaddleClientEvent::StatusPreferenceChanged { preference } => {
                SessionEvent::StatusPreference(preference)
            }
            WaddleClientEvent::MessageRejected {
                stanza_id,
                from,
                to,
                reason,
            } => SessionEvent::Rejected {
                id: stanza_id.to_string(),
                from: from.to_string(),
                to: to.map(|jid| jid.to_string()),
                reason,
            },
            WaddleClientEvent::Call { event } => match session_calls::call_event_from(event) {
                Some(event) => SessionEvent::Call(Box::new(event)),
                None => return,
            },
            WaddleClientEvent::Error { description } => {
                tracing::warn!(%description, "xmpp client error");
                return;
            }
            // History arrives through fetched pages only (ADR-0019), and the
            // rest has no Linux surface yet.
            _ => return,
        };
        // The receiver lives as long as the window; a send after it closes
        // has nobody to tell.
        let _ = self.0.send_blocking(forwarded);
    }
}

#[derive(Clone)]
pub struct Session {
    /// Also used by the profile verbs (`session_profile.rs`).
    pub(crate) client: Arc<WaddleClient>,
    /// For XEP-0363 uploads and fetching shared files.
    pub(crate) transfers: attachments::Transfers,
    pub me: Me,
    /// This install's XMPP resource, which names this device in calls.
    pub(crate) resource: String,
}

impl Session {
    /// Start a session and return it with its event stream.
    pub fn start(
        account: &StoredAccount,
        transfers: attachments::Transfers,
    ) -> (Self, async_channel::Receiver<SessionEvent>) {
        let (sender, receiver) = async_channel::unbounded();
        let config = WaddleConfig {
            server_url: account.session.websocket_url.to_string(),
            jid: account.session.jid.to_string(),
            access_token: account.session.session_id.expose().to_string(),
            resource: account.resource.clone(),
            // This client never resumes, so it must not ask the server to
            // park the session (that suppresses push; see #1987).
            resumable: false,
        };
        let client = WaddleClient::new(config, Box::new(Forwarder(sender.clone())));
        let followed = crate::account_files::Paths::system()
            .followed_spaces(&crate::accounts::AccountKey::of(account));
        let hooks = Self::remote_hooks(&client, sender, followed);
        let session = Self {
            client,
            transfers,
            resource: account.resource.clone(),
            me: Me {
                bare: account.session.jid.clone(),
                nick: account.session.username.clone(),
            },
        };
        // The store is set before the first connection, so no followed-Space
        // verb can run against the in-memory default.
        let first = Arc::clone(&session.client);
        runtime::spawn(async move {
            hooks.await;
            first.connect().await
        });
        (session, receiver)
    }

    pub fn connect(&self) {
        let client = Arc::clone(&self.client);
        runtime::spawn(async move { client.connect().await });
    }

    pub async fn disconnect(&self) {
        let client = Arc::clone(&self.client);
        let _ = runtime::spawn(async move { client.disconnect().await }).await;
    }

    /// The rooms, which of them are members-only (their XEP-0492 default
    /// notification mode differs), and the images each home Space published,
    /// by the Space's name.
    pub async fn rooms(&self) -> (Vec<Conversation>, HashSet<String>, SpaceImages) {
        let client = Arc::clone(&self.client);
        let topology = runtime::spawn(async move { client.discover_topology().await }).await;
        match topology {
            Ok(topology) => {
                let members_only = topology
                    .channels
                    .iter()
                    .filter(|channel| channel.members_only == Some(true))
                    .map(|channel| channel.room_jid.clone())
                    .collect();
                let images = SpaceImages {
                    avatars: topology
                        .spaces
                        .iter()
                        .filter_map(|space| Some((space.name.clone(), space.avatar_url.clone()?)))
                        .collect(),
                    banners: topology
                        .spaces
                        .iter()
                        .filter_map(|space| Some((space.name.clone(), space.banner_url.clone()?)))
                        .collect(),
                };
                (rooms_from(topology), members_only, images)
            }
            _ => Default::default(),
        }
    }

    /// The account's stored XEP-0492 modes for rooms and DMs.
    pub async fn notify_bookmarks(&self) -> (Vec<WaddleBookmarkItem>, Vec<WaddleDmBookmarkItem>) {
        let client = Arc::clone(&self.client);
        let rooms = Arc::clone(&client);
        let (rooms, directs) = tokio::join!(
            runtime::spawn(async move { rooms.fetch_user_bookmarks().await }),
            runtime::spawn(async move { client.fetch_dm_bookmarks().await }),
        );
        let rooms = rooms.ok().and_then(Result::ok).unwrap_or_default();
        let directs = directs.ok().and_then(Result::ok).unwrap_or_default();
        (rooms, directs)
    }

    /// Store a conversation's notification mode on the account. `None` if
    /// the server did not take it.
    pub async fn set_notify_mode(
        &self,
        conversation: &Conversation,
        mode: NotifyMode,
        rich: bool,
    ) -> Option<Stored> {
        let client = Arc::clone(&self.client);
        let jid = conversation.jid.clone();
        let name = conversation.name.clone();
        match conversation.kind {
            Kind::Room => runtime::spawn(async move {
                client
                    .set_room_notification_mode(jid, mode.ffi(), Some(name), rich)
                    .await
            })
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(notify::room_outcome),
            Kind::Direct => runtime::spawn(async move {
                client.set_dm_notification_mode(jid, mode.ffi(), rich).await
            })
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(notify::dm_outcome),
        }
    }

    /// XEP-0430 inbox: every conversation with its unread count.
    pub async fn inbox(&self) -> Vec<WaddleInboxEntry> {
        let client = Arc::clone(&self.client);
        match runtime::spawn(async move {
            client
                .fetch_inbox(WaddleInboxReadFilter::All, WaddleInboxMessageContent::Omit)
                .await
        })
        .await
        {
            Ok(Ok(inbox)) => inbox.conversations,
            Ok(Err(error)) => {
                tracing::warn!(?error, "could not fetch the inbox");
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }

    pub fn mark_read(&self, conversation: &Conversation) {
        let client = Arc::clone(&self.client);
        let jid = conversation.jid.clone();
        let thread = conversation.thread.as_ref().map(|thread| thread.id.clone());
        runtime::spawn(async move {
            if let Err(error) = client.mark_inbox_read(jid, thread).await {
                tracing::warn!(?error, "could not mark the conversation read");
            }
        });
    }

    pub fn join(&self, room: &Conversation) {
        let client = Arc::clone(&self.client);
        let (jid, nick) = (room.jid.clone(), self.me.nick.clone());
        runtime::spawn(async move { client.join_room(jid, nick, None).await });
    }

    /// The newest page before `before` (or the newest page), oldest first.
    /// Thread views page the full room or personal archive. Reactions,
    /// corrections and Jev judgments can omit XEP-0201 thread metadata, so
    /// server-side thread filtering would lose updates to archived replies.
    /// The UI selects content while retaining this unfiltered page cursor.
    pub async fn history(
        &self,
        conversation: &Conversation,
        before: Option<String>,
    ) -> Result<HistoryPage, String> {
        let client = Arc::clone(&self.client);
        let peer = conversation.jid.clone();
        let kind = conversation.kind;
        let page = runtime::spawn(async move {
            match kind {
                Kind::Room => client.fetch_room_history(peer, PAGE_SIZE, before).await,
                Kind::Direct => client.fetch_dm_history(peer, PAGE_SIZE, before).await,
            }
        })
        .await
        .map_err(|_| "History loading was interrupted.".to_string())?;
        let peer: BareJid = conversation
            .jid
            .parse()
            .map_err(|_| "The conversation address is invalid.".to_string())?;
        Ok(history_page(page, &peer, kind, &self.me))
    }

    /// Send `draft`. True when the stanza was written.
    pub async fn send(&self, jid: &str, kind: Kind, draft: Draft) -> bool {
        let Draft {
            mut body,
            origin_id,
            quote,
            files,
            mentionable,
            markup,
            thread,
            sticker,
        } = draft;
        let mut options = WaddleSendOptions {
            stanza_id: Some(origin_id),
            shared_files: files,
            // A sticker's text is its description, not typed mentions.
            mention_directory: mention_directory(kind, &mentionable).filter(|_| sticker.is_none()),
            sticker,
            thread: thread.as_ref().map(Thread::wire),
            ..WaddleSendOptions::default()
        };
        options.markup_spans = markup::to_wire(&markup, 0);
        if let Some(quote) = quote {
            let (quoted, start, end) =
                waddle_client_session::with_reply_fallback(&quote.sender, &quote.text, &body);
            body = quoted;
            // The spans sit after the quote, which `end` characters cover.
            options.markup_spans = markup::to_wire(&markup, end as usize);
            options.fallback = Some(WaddleFallbackRange { start, end });
            options.reply = Some(WaddleReplyTarget {
                author_jid: reply_author(kind, jid, &quote, &self.me),
                message_id: quote.id,
            });
        }
        let client = Arc::clone(&self.client);
        let peer = jid.to_string();
        let outcome = runtime::spawn(async move {
            match kind {
                Kind::Room => {
                    client
                        .send_groupchat_message(peer, body, Some(options))
                        .await
                }
                Kind::Direct => client.send_chat_message(peer, body, Some(options)).await,
            }
        })
        .await;
        matches!(outcome, Ok(WaddleSendMessageOutcome::Sent { .. }))
    }

    /// Encrypt and upload a file as the web client does (XEP-0448 over
    /// XEP-0363), ready to share in a message (XEP-0447).
    pub async fn upload(&self, file: Outgoing) -> Result<Uploaded, TransferError> {
        let client = Arc::clone(&self.client);
        let transfers = self.transfers.clone();
        runtime::spawn(async move {
            let sealed = attachments::seal(&file.bytes)?;
            let size =
                u64::try_from(sealed.ciphertext.len()).map_err(|_| TransferError::TooLarge)?;
            let service = client
                .discover_upload_service()
                .await
                .ok_or(TransferError::NoUploadService)?;
            let slot = client
                .request_upload_slot(
                    service,
                    attachments::upload_name(&file.name),
                    size,
                    "application/octet-stream".to_string(),
                )
                .await
                .ok_or(TransferError::SlotRefused)?;
            // The GET address must be fetchable by this client too.
            transfers.check(&slot.get_url)?;
            let headers: Vec<(String, String)> = slot
                .put_headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect();
            transfers
                .put(&slot.put_url, &headers, sealed.ciphertext.clone())
                .await?;
            Ok(shared_file(&file, &sealed, slot.get_url))
        })
        .await
        .map_err(|_| TransferError::Interrupted)?
    }

    /// Fetch a shared file, check it, and decrypt it if it is encrypted.
    pub async fn fetch(&self, attachment: Attachment) -> Result<Vec<u8>, TransferError> {
        let transfers = self.transfers.clone();
        runtime::spawn(async move {
            let sources = match &attachment.encryption {
                Some(encryption) => encryption.sources.clone(),
                None => vec![attachment.url.clone()],
            };
            let mut last = TransferError::InsecureUrl;
            for source in sources {
                match transfers.fetch(&source).await {
                    Ok(bytes) => {
                        return match &attachment.encryption {
                            Some(encryption) => Ok(attachments::open(
                                &bytes,
                                &encryption.cipher,
                                &encryption.key_b64,
                                &encryption.iv_b64,
                                &encryption.sha256_b64,
                            )?),
                            None => Ok(bytes),
                        };
                    }
                    Err(error) => last = error,
                }
            }
            Err(last)
        })
        .await
        .map_err(|_| TransferError::Interrupted)?
    }

    /// XEP-0444: replace this account's reactions on `target`.
    pub async fn react(&self, jid: &str, kind: Kind, target: String, emojis: Vec<String>) -> bool {
        let client = Arc::clone(&self.client);
        let peer = jid.to_string();
        runtime::spawn(async move {
            client
                .send_reaction(peer, target, emojis, kind.audience())
                .await
        })
        .await
        .unwrap_or(false)
    }

    /// XEP-0308: replace the body of the message with `correction_id`. The
    /// correction carries the new body's mentions and markup, as a fresh
    /// send would.
    pub async fn correct(
        &self,
        jid: &str,
        kind: Kind,
        correction_id: String,
        body: String,
        mentionable: &[Mentionable],
        markup: &[Span],
    ) -> bool {
        let options = WaddleSendOptions {
            markup_spans: markup::to_wire(markup, 0),
            mention_directory: mention_directory(kind, mentionable),
            ..WaddleSendOptions::default()
        };
        let client = Arc::clone(&self.client);
        let peer = jid.to_string();
        let outcome = runtime::spawn(async move {
            client
                .send_correction(peer, correction_id, body, kind.audience(), Some(options))
                .await
        })
        .await;
        matches!(outcome, Ok(WaddleSendMessageOutcome::Sent { .. }))
    }

    /// The display name the client learned for the bare JID `jid`.
    pub fn display_name(&self, jid: &str) -> Option<String> {
        self.client.display_name(jid.to_string())
    }

    /// XEP-0055: people in the account domain's user directory whose
    /// username matches `query`, as mention candidates. `None` when the
    /// search fails.
    pub async fn search_users(&self, query: String) -> Option<Vec<Mentionable>> {
        let client = Arc::clone(&self.client);
        match runtime::spawn(async move { client.search_users(query).await }).await {
            Ok(Ok(entries)) => Some(directory_people(entries)),
            Ok(Err(error)) => {
                tracing::debug!(?error, "could not search the user directory");
                None
            }
            Err(_) => None,
        }
    }

    /// XEP-0050: the server's extension commands. `None` when discovery
    /// fails.
    pub async fn extension_commands(&self) -> Option<Vec<WaddleExtensionCommand>> {
        let client = Arc::clone(&self.client);
        match runtime::spawn(async move { client.discover_extension_commands().await }).await {
            Ok(Ok(commands)) => Some(commands),
            Ok(Err(error)) => {
                tracing::debug!(?error, "could not discover extension commands");
                None
            }
            Err(_) => None,
        }
    }

    /// XEP-0050 §2.4: start a command, in `room` when run from one.
    pub async fn invoke_extension_command(
        &self,
        command: &WaddleExtensionCommand,
        room: Option<String>,
    ) -> Option<WaddleExtensionCommandResult> {
        let client = Arc::clone(&self.client);
        let (service, node) = (command.service_jid.clone(), command.node.clone());
        runtime::spawn(async move { client.invoke_extension_command(service, node, room).await })
            .await
            .ok()?
            .map_err(|error| tracing::debug!(?error, "extension command failed"))
            .ok()
    }

    /// XEP-0050 §3: advance a command session with `action`.
    pub async fn submit_extension_command(
        &self,
        command: &WaddleExtensionCommand,
        session_id: Option<String>,
        fields: Vec<WaddleExtensionFormField>,
        action: WaddleAdhocAction,
        room: Option<String>,
    ) -> Option<WaddleExtensionCommandResult> {
        let client = Arc::clone(&self.client);
        let (service, node) = (command.service_jid.clone(), command.node.clone());
        runtime::spawn(async move {
            client
                .submit_extension_command_form(service, node, session_id, fields, action, room)
                .await
        })
        .await
        .ok()?
        .map_err(|error| tracing::debug!(?error, "extension command failed"))
        .ok()
    }

    /// XEP-0424: retract the message with `reference_id`.
    pub async fn retract(&self, jid: &str, kind: Kind, reference_id: String) -> bool {
        let client = Arc::clone(&self.client);
        let peer = jid.to_string();
        runtime::spawn(async move {
            client
                .send_retraction(peer, reference_id, kind.audience())
                .await
        })
        .await
        .unwrap_or(false)
    }
}

/// Whom a send's typed `@label`s may resolve to (XEP-0372): in a room the
/// occupants whose real JID is known, directory users found from this
/// room's composer, and the room broadcasts; in a DM the peer only.
fn mention_directory(kind: Kind, mentionable: &[Mentionable]) -> Option<WaddleMentionDirectory> {
    Some(WaddleMentionDirectory {
        targets: mentionable
            .iter()
            .map(|person| WaddleMentionTarget {
                label: person.nick.clone(),
                jid: person.jid.clone(),
                // `None` lets the client fill in the name it learned for `jid`.
                display_name: person.display_name.clone(),
            })
            .collect(),
        broadcasts: kind == Kind::Room,
    })
}

/// Directory entries with a valid JID and username, by bare JID.
fn directory_people(entries: Vec<WaddleUserSearchEntry>) -> Vec<Mentionable> {
    entries
        .into_iter()
        .filter_map(|entry| {
            let jid = entry.jid.parse::<Jid>().ok()?.to_bare();
            let username = entry.username.trim();
            (!username.is_empty() && !username.contains(char::is_whitespace)).then(|| Mentionable {
                nick: username.to_string(),
                jid: jid.to_string(),
                display_name: entry.display_name,
            })
        })
        .collect()
}

/// The XEP-0447 file for an upload, and the core's view of it.
fn shared_file(file: &Outgoing, sealed: &attachments::Sealed, get_url: String) -> Uploaded {
    let wire = WaddleSharedFile {
        url: get_url.clone(),
        name: Some(file.name.clone()),
        media_type: Some(file.media_type.clone()),
        size: u64::try_from(file.bytes.len()).ok(),
        width: None,
        height: None,
        desc: None,
        hashes: vec![WaddleStickerHash {
            algo: attachments::SHA_256.to_string(),
            value_b64: sealed.plaintext_sha256_b64.clone(),
        }],
        disposition: attachments::disposition(&file.media_type).to_string(),
        encrypted: Some(WaddleEncryptedFile {
            cipher: attachments::AES_256_GCM.to_string(),
            key_b64: sealed.key_b64.clone(),
            iv_b64: sealed.iv_b64.clone(),
            hashes: vec![WaddleEncryptedFileHash {
                algo: attachments::SHA_256.to_string(),
                value_b64: sealed.ciphertext_sha256_b64.clone(),
            }],
            sources: vec![get_url],
        }),
    };
    let attachment = attachment_from(&wire);
    Uploaded { wire, attachment }
}

/// The core's view of a shared file.
pub fn attachment_from(file: &WaddleSharedFile) -> Attachment {
    Attachment {
        url: file.url.clone(),
        name: file.name.clone(),
        media_type: file.media_type.clone(),
        size: file.size,
        inline: file.disposition == "inline",
        encryption: file.encrypted.as_ref().map(|encrypted| Encryption {
            cipher: encrypted.cipher.clone(),
            key_b64: encrypted.key_b64.clone(),
            iv_b64: encrypted.iv_b64.clone(),
            sha256_b64: encrypted
                .hashes
                .iter()
                .filter(|hash| hash.algo.eq_ignore_ascii_case(attachments::SHA_256))
                .map(|hash| hash.value_b64.clone())
                .collect(),
            sources: if encrypted.sources.is_empty() {
                vec![file.url.clone()]
            } else {
                encrypted.sources.clone()
            },
        }),
    }
}

/// XEP-0461 `to`: the quoted message's author. In a room, its occupant
/// JID; in a DM, whichever side wrote it.
fn reply_author(kind: Kind, conversation: &str, quote: &Quote, me: &Me) -> String {
    match kind {
        Kind::Room => format!("{conversation}/{}", quote.sender),
        Kind::Direct if quote.own => me.bare.to_string(),
        Kind::Direct => conversation.to_string(),
    }
}

/// Rooms for the sidebar: channels in catalogue order, then group DMs.
/// Rooms the user left are not listed.
pub fn rooms_from(topology: WaddleTopology) -> Vec<Conversation> {
    let mut channels: Vec<WaddleChannel> = topology
        .channels
        .into_iter()
        .filter(|channel| !channel.has_left)
        .collect();
    channels.sort_by(|a, b| {
        (
            a.is_group_dm,
            a.space_id.as_str(),
            a.position,
            a.name.as_str(),
        )
            .cmp(&(
                b.is_group_dm,
                b.space_id.as_str(),
                b.position,
                b.name.as_str(),
            ))
    });
    channels
        .into_iter()
        .map(|channel| {
            let flavor = if channel.is_group_dm {
                Flavor::Group
            } else if channel.channel_type == "forum" {
                Flavor::Forum
            } else {
                Flavor::Plain
            };
            let name = channel.bookmark_name.unwrap_or(channel.name);
            Conversation {
                name: if flavor == Flavor::Group && name.trim().is_empty() {
                    "Group chat".to_string()
                } else {
                    name
                },
                jid: channel.room_jid,
                kind: Kind::Room,
                autojoin: channel.autojoin,
                flavor,
                thread: None,
            }
        })
        .collect()
}

/// DMs for the sidebar from the inbox, most recent first.
pub fn direct_from(inbox: &[WaddleInboxEntry]) -> Vec<Conversation> {
    let mut entries: Vec<&WaddleInboxEntry> = inbox
        .iter()
        .filter(|entry| entry.kind == "direct" && entry.thread_id.is_none())
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.last_updated.unwrap_or(0)));
    entries
        .into_iter()
        .filter_map(|entry| direct_conversation(&entry.partner))
        .collect()
}

/// A DM conversation with this peer, named by its local part.
pub fn direct_conversation(peer: &str) -> Option<Conversation> {
    let bare: BareJid = peer.parse().ok()?;
    Some(Conversation {
        name: display_name(&bare),
        jid: bare.to_string(),
        kind: Kind::Direct,
        autojoin: false,
        flavor: Flavor::Plain,
        thread: None,
    })
}

/// XEP-0372 mention of `me`, or an XEP-0513 room mention that reaches it.
/// `@here` (`active='true'`) addresses whoever was active when it was
/// sent, so an archived or delayed copy of it mentions nobody.
pub(crate) fn mentions(
    broadcast: Option<&str>,
    uris: &[String],
    me: &BareJid,
    archived: bool,
) -> bool {
    let room = match broadcast {
        Some("everyone") => true,
        Some(_) => !archived,
        None => false,
    };
    room || uris
        .iter()
        .any(|uri| bare_jid_of_xmpp_uri(uri).as_ref() == Some(me))
}

fn display_name(jid: &BareJid) -> String {
    jid.node()
        .map(|node| node.as_str().to_string())
        .unwrap_or_else(|| jid.to_string())
}

/// Place a live message in its room or DM.
pub fn arrival(message: WaddleMessage, me: &Me) -> Option<Arrival> {
    let from: Jid = message.from.as_deref()?.parse().ok()?;
    match message.message_type.as_str() {
        "groupchat" => room_arrival(message, from, me),
        "chat" if !message.muc_user && !message.is_muc => direct_arrival(message, from, me),
        _ => None,
    }
}

fn room_arrival(message: WaddleMessage, from: Jid, me: &Me) -> Option<Arrival> {
    let room = from.to_bare();
    let delayed = message.timestamp.is_some();
    let thread = Thread::from_wire(message.thread.clone(), message.parent_thread_id.clone());
    let Some(nick) = from
        .resource()
        .map(|resource| resource.as_str().to_string())
    else {
        // Only the bare room can attach judgments or relay moderation.
        if let Some(scores) = message
            .safety_scores
            .and_then(|scores| judgments::fastening(&room, scores))
        {
            return Some(Arrival {
                conversation: room.to_string(),
                kind: Kind::Room,
                thread: None,
                message: IncomingMessage {
                    safety_scores: Some(scores),
                    timestamp_ms: timestamp_ms(message.timestamp.as_deref()),
                    ..IncomingMessage::default()
                },
                mentions_me: false,
                delayed,
            });
        }
        let target = message.moderation_target_id?;
        return Some(Arrival {
            conversation: room.to_string(),
            kind: Kind::Room,
            message: IncomingMessage {
                moderates_id: Some(target),
                timestamp_ms: timestamp_ms(message.timestamp.as_deref()),
                ..IncomingMessage::default()
            },
            thread,
            mentions_me: false,
            delayed,
        });
    };
    let stanza_id = verified_stanza_id(&message.stanza_ids, &room);
    record_media(room.as_str(), stanza_id.as_deref(), &message);
    record_markup(
        room.as_str(),
        &[
            stanza_id.as_deref(),
            message.origin_id.as_deref(),
            message.id.as_deref(),
        ],
        &Markup::of(&message),
    );
    let mentions_me = mentions(
        message.broadcast_mention.as_deref(),
        &message.mention_uris,
        &me.bare,
        delayed,
    );
    let own = nick == me.nick;
    let score_target = judgments::target(&room, stanza_id.as_deref(), message.origin_id.as_deref());
    let incoming = IncomingMessage {
        score_target,
        reference_id: stanza_id.clone(),
        stanza_id,
        origin_id: message.origin_id,
        message_id: message.id,
        own,
        body: reply_body(
            message.body,
            message.reply_fallback_start,
            message.reply_fallback_end,
        ),
        timestamp_ms: timestamp_ms(message.timestamp.as_deref()),
        replaces_id: message.replaces_id,
        // A retraction relayed by the room on a moderator's behalf comes
        // from the room itself (above), never from an occupant.
        retracts_id: message.retracts_id,
        moderates_id: None,
        tombstone: message.is_retracted,
        reply_to: message.reply_to_id.map(|id| ReplyTo {
            id,
            sender: message.reply_to_sender.as_deref().and_then(occupant_nick),
        }),
        reaction: reaction(message.reaction_target_id, message.reaction_emojis),
        attachments: message.shared_files.iter().map(attachment_from).collect(),
        sender: nick,
        // A live room message does not expose the occupant's real JID.
        author_id: None,
        ..IncomingMessage::default()
    };
    Some(Arrival {
        conversation: room.to_string(),
        kind: Kind::Room,
        message: incoming,
        thread,
        mentions_me: mentions_me && !own,
        delayed,
    })
}

fn direct_arrival(message: WaddleMessage, from: Jid, me: &Me) -> Option<Arrival> {
    let delayed = message.timestamp.is_some();
    let thread = Thread::from_wire(message.thread.clone(), message.parent_thread_id.clone());
    let from_me = from.to_bare() == me.bare;
    let own = from_me || message.carbon == Some(WaddleCarbonDirection::Sent);
    let peer = if own {
        message.to.as_deref()?.parse::<Jid>().ok()?.to_bare()
    } else {
        from.to_bare()
    };
    if peer == me.bare {
        return None;
    }
    let reference_id = message.origin_id.clone().or_else(|| message.id.clone());
    record_media(peer.as_str(), reference_id.as_deref(), &message);
    record_markup(
        peer.as_str(),
        &[
            reference_id.as_deref(),
            message.origin_id.as_deref(),
            message.id.as_deref(),
        ],
        &Markup::of(&message),
    );
    let incoming = IncomingMessage {
        stanza_id: verified_stanza_id(&message.stanza_ids, &me.bare),
        origin_id: message.origin_id,
        message_id: message.id,
        reference_id,
        sender: if own {
            me.nick.clone()
        } else {
            display_name(&peer)
        },
        author_id: Some(if own {
            me.bare.to_string()
        } else {
            peer.to_string()
        }),
        own,
        body: reply_body(
            message.body,
            message.reply_fallback_start,
            message.reply_fallback_end,
        ),
        timestamp_ms: timestamp_ms(message.timestamp.as_deref()),
        replaces_id: message.replaces_id,
        retracts_id: message.retracts_id,
        moderates_id: None,
        tombstone: message.is_retracted,
        reply_to: message.reply_to_id.map(|id| ReplyTo { id, sender: None }),
        reaction: reaction(message.reaction_target_id, message.reaction_emojis),
        attachments: message.shared_files.iter().map(attachment_from).collect(),
        ..IncomingMessage::default()
    };
    Some(Arrival {
        conversation: peer.to_string(),
        kind: Kind::Direct,
        message: incoming,
        thread,
        mentions_me: false,
        delayed,
    })
}

fn history_page(
    page: waddle_xmpp_client_ffi::WaddleMamPage,
    conversation: &BareJid,
    kind: Kind,
    me: &Me,
) -> HistoryPage {
    let messages = page
        .messages
        .into_iter()
        .filter_map(|message| {
            let thread =
                Thread::from_wire(message.thread.clone(), message.parent_thread_id.clone());
            Some(HistoryMessage {
                thread,
                message: archived_from(message, conversation, kind, me)?,
            })
        })
        .collect();
    HistoryPage {
        messages,
        first_id: page.first_id,
        complete: page.is_complete,
    }
}

/// An archived message of `conversation` in the core's terms.
pub fn archived_from(
    message: WaddleArchivedMessage,
    conversation: &BareJid,
    kind: Kind,
    me: &Me,
) -> Option<IncomingMessage> {
    let from: Jid = message.from.as_deref()?.parse().ok()?;
    let timestamp = timestamp_ms(message.timestamp.as_deref());
    if kind == Kind::Room
        && (from.to_bare() != *conversation || message.message_type != "groupchat")
    {
        return None;
    }
    let (sender, own, reference_id, author_id) = match kind {
        Kind::Room => {
            let Some(nick) = from
                .resource()
                .map(|resource| resource.as_str().to_string())
            else {
                if let Some(scores) = message
                    .safety_scores
                    .and_then(|scores| judgments::fastening(conversation, scores))
                {
                    return Some(IncomingMessage {
                        safety_scores: Some(scores),
                        timestamp_ms: timestamp,
                        ..IncomingMessage::default()
                    });
                }
                let target = message.moderation_target_id?;
                return Some(IncomingMessage {
                    moderates_id: Some(target),
                    timestamp_ms: timestamp,
                    ..IncomingMessage::default()
                });
            };
            // The real JID, when the archive exposes it, outlasts the nick.
            let author_id = message
                .author_real_jid
                .as_deref()
                .and_then(|real| real.parse::<Jid>().ok())
                .map(|real| real.to_bare().to_string());
            let own = match author_id.as_deref() {
                Some(real) => real == me.bare.as_str(),
                None => nick == me.nick,
            };
            // The room archive's id is the room's stanza id (XEP-0313).
            (nick, own, Some(message.mam_id.clone()), author_id)
        }
        Kind::Direct => {
            let own = from.to_bare() == me.bare;
            let sender = if own {
                me.nick.clone()
            } else {
                display_name(conversation)
            };
            let reference = message.origin_id.clone().or_else(|| message.id.clone());
            (sender, own, reference, Some(from.to_bare().to_string()))
        }
    };
    media_index::record(
        conversation.as_str(),
        reference_id.as_deref(),
        MessageMedia::from_wire(
            &message.link_previews,
            message.is_sticker,
            message.sticker_pack.as_ref(),
        ),
    );
    record_markup(
        conversation.as_str(),
        &[reference_id.as_deref(), message.origin_id.as_deref()],
        &Markup {
            body: message.body.as_deref(),
            spans: &message.markup_spans,
            references: &message.references,
            broadcasts: &message.broadcast_spans,
            fallback: message.reply_fallback_start.zip(message.reply_fallback_end),
            replaces: message.replaces_id.as_deref(),
        },
    );
    let score_target = (kind == Kind::Room)
        .then(|| {
            judgments::target(
                conversation,
                Some(&message.mam_id),
                message.origin_id.as_deref(),
            )
        })
        .flatten();
    Some(IncomingMessage {
        score_target,
        stanza_id: Some(message.mam_id),
        origin_id: message.origin_id,
        message_id: message.id,
        reference_id,
        sender,
        author_id,
        own,
        body: reply_body(
            message.body,
            message.reply_fallback_start,
            message.reply_fallback_end,
        ),
        timestamp_ms: timestamp,
        replaces_id: message.replaces_id,
        retracts_id: message.retracts_id,
        moderates_id: None,
        tombstone: message.is_retracted,
        reply_to: message.reply_to_id.map(|id| ReplyTo {
            id,
            sender: match kind {
                Kind::Room => message.reply_to_sender.as_deref().and_then(occupant_nick),
                Kind::Direct => None,
            },
        }),
        reaction: reaction(message.reaction_target_id, message.reaction_emojis),
        attachments: message.shared_files.iter().map(attachment_from).collect(),
        ..IncomingMessage::default()
    })
}

/// What a wire message says about its markup.
struct Markup<'a> {
    body: Option<&'a str>,
    spans: &'a [WaddleMarkupSpan],
    /// XEP-0372 references and XEP-0513 room mentions, drawn as mentions.
    references: &'a [WaddleReference],
    broadcasts: &'a [WaddleBroadcastSpan],
    fallback: Option<(u32, u32)>,
    /// The message this one corrects.
    replaces: Option<&'a str>,
}

impl<'a> Markup<'a> {
    fn of(message: &'a WaddleMessage) -> Self {
        Self {
            body: message.body.as_deref(),
            spans: &message.markup_spans,
            references: &message.references,
            broadcasts: &message.broadcast_spans,
            fallback: message.reply_fallback_start.zip(message.reply_fallback_end),
            replaces: message.replaces_id.as_deref(),
        }
    }
}

/// Remember the XEP-0394 spans and the mentions a message carries, moved
/// onto the body the timeline shows (the shared timeline has no place for
/// them; see `markup.rs`). A correction records them under the id it replaces, so
/// the corrected row draws the new markup, or none.
fn record_markup(conversation: &str, ids: &[Option<&str>], markup: &Markup<'_>) {
    let Some(wire_body) = markup.body else {
        return;
    };
    let (start, end) = markup.fallback.unzip();
    let body = reply_body(Some(wire_body.to_string()), start, end).unwrap_or_default();
    let mut spans = markup::from_wire(markup.spans);
    spans.extend(markup::mentions(markup.references, markup.broadcasts));
    let spans = markup::without_fallback(spans, wire_body.chars().count(), markup.fallback);
    match markup.replaces {
        Some(replaced) => markup::record(conversation, &[replaced], &body, &spans, true),
        None => {
            let ids: Vec<&str> = ids.iter().flatten().copied().collect();
            // A reply is kept even when plain, so its pin reads without
            // the fallback quote.
            markup::record(conversation, &ids, &body, &spans, markup.fallback.is_some());
        }
    }
}

/// Remember the link preview cards and sticker marker a live message
/// carries, which the shared timeline has no place for.
fn record_media(conversation: &str, reference: Option<&str>, message: &WaddleMessage) {
    media_index::record(
        conversation,
        reference,
        MessageMedia::from_wire(
            &message.link_previews,
            message.is_sticker,
            message.sticker_pack.as_ref(),
        ),
    );
}

/// The stanza id `by` the expected archive (XEP-0359 §Security
/// Considerations): anyone can put a `<stanza-id/>` on what they send.
fn verified_stanza_id(ids: &[WaddleStanzaId], authority: &BareJid) -> Option<String> {
    ids.iter()
        .find(|id| id.by.parse::<BareJid>().is_ok_and(|by| &by == authority))
        .map(|id| id.id.clone())
}

fn reaction(target: Option<String>, emojis: Vec<String>) -> Option<ReactionUpdate> {
    target.map(|target_id| ReactionUpdate { target_id, emojis })
}

fn reply_body(body: Option<String>, start: Option<u32>, end: Option<u32>) -> Option<String> {
    let body = body?;
    Some(match (start, end) {
        (Some(start), Some(end)) => strip_fallback(&body, start, end),
        _ => body,
    })
}

/// `room@muc.example/nick` → `nick`.
fn occupant_nick(full: &str) -> Option<String> {
    let jid: Jid = full.parse().ok()?;
    jid.resource().map(|resource| resource.as_str().to_string())
}

fn timestamp_ms(raw: Option<&str>) -> i64 {
    raw.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|at| at.timestamp_millis())
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn me() -> Me {
        Me {
            bare: "david@waddle.social".parse().expect("jid"),
            nick: "david".into(),
        }
    }

    fn channel(name: &str, position: i32, group_dm: bool) -> WaddleChannel {
        WaddleChannel {
            id: name.into(),
            room_jid: format!("{name}@muc.waddle.social"),
            name: name.into(),
            description: None,
            channel_type: "text".into(),
            position,
            space_id: "default".into(),
            autojoin: true,
            has_left: false,
            bookmark_name: None,
            is_group_dm: group_dm,
            members_only: None,
            pin_permission: None,
        }
    }

    fn stanza_id(id: &str, by: &str) -> WaddleStanzaId {
        WaddleStanzaId {
            id: id.into(),
            by: by.into(),
        }
    }

    pub(crate) fn wire(from: &str, kind: &str, body: &str) -> WaddleMessage {
        WaddleMessage {
            call_notice: None,
            id: Some("m1".into()),
            from: Some(from.into()),
            to: Some("david@waddle.social/linux".into()),
            body: Some(body.into()),
            subject: None,
            message_type: kind.into(),
            timestamp: Some("2026-10-18T12:00:00Z".into()),
            stanza_id: None,
            stanza_id_by: None,
            stanza_ids: Vec::new(),
            origin_id: Some("o1".into()),
            replaces_id: None,
            retracts_id: None,
            retraction_id: None,
            is_retracted: false,
            moderation_target_id: None,
            moderated_by: None,
            moderation_reason: None,
            reaction_target_id: None,
            reaction_emojis: Vec::new(),
            chat_state: None,
            displayed_marker_requested: false,
            displayed_marker_id: None,
            is_muc: kind == "groupchat",
            muc_user: false,
            muc_status_codes: Vec::new(),
            thread: None,
            parent_thread_id: None,
            markup_spans: Vec::new(),
            broadcast_mention: None,
            broadcast_spans: Vec::new(),
            mention_uris: Vec::new(),
            references: Vec::new(),
            forum_post_kind: None,
            forum_title: None,
            is_sticker: false,
            sticker_pack: None,
            link_previews: Vec::new(),
            pin_event: None,
            call_thread_ended: None,
            safety_scores: None,
            carbon: None,
            reply_to_id: None,
            reply_to_sender: None,
            reply_fallback_start: None,
            reply_fallback_end: None,
            call_thread: None,
            shared_files: Vec::new(),
            mds_displayed: None,
            in_call_reaction: None,
            sender_display_name: None,
        }
    }

    fn archived(real: Option<&str>) -> WaddleArchivedMessage {
        WaddleArchivedMessage {
            mam_id: "s1".into(),
            query_id: None,
            id: Some("m1".into()),
            stanza_id: None,
            stanza_id_by: None,
            stanza_ids: Vec::new(),
            origin_id: Some("o1".into()),
            timestamp: Some("2026-10-18T12:00:00Z".into()),
            from: Some("general@muc.waddle.social/david".into()),
            to: None,
            message_type: "groupchat".into(),
            body: Some("hi".into()),
            subject: None,
            replaces_id: None,
            retracts_id: None,
            retraction_id: None,
            is_retracted: false,
            moderation_target_id: None,
            moderated_by: None,
            moderation_reason: None,
            reaction_target_id: None,
            reaction_emojis: Vec::new(),
            thread: None,
            parent_thread_id: None,
            reply_to_id: None,
            reply_to_sender: None,
            reply_fallback_start: None,
            reply_fallback_end: None,
            markup_spans: Vec::new(),
            broadcast_mention: None,
            broadcast_spans: Vec::new(),
            mention_uris: Vec::new(),
            references: Vec::new(),
            forum_post_kind: None,
            forum_title: None,
            is_sticker: false,
            sticker_pack: None,
            muc_user: false,
            author_real_jid: real.map(str::to_string),
            call_thread: None,
            call_thread_ended: None,
            safety_scores: None,
            shared_files: Vec::new(),
            link_previews: Vec::new(),
            call_event: None,
            sender_display_name: None,
        }
    }

    #[test]
    fn rooms_are_channels_in_catalogue_order_then_group_dms() {
        let mut left = channel("old", 3, false);
        left.has_left = true;
        let mut forum = channel("ideas", 4, false);
        forum.channel_type = "forum".into();
        let rooms = rooms_from(WaddleTopology {
            spaces: Vec::new(),
            channels: vec![
                channel("random", 2, false),
                channel("dm-ann-bob", 0, true),
                left,
                channel("general", 1, false),
                forum,
            ],
            bookmarks_loaded: true,
        });
        let names: Vec<&str> = rooms.iter().map(|room| room.name.as_str()).collect();
        assert_eq!(names, ["general", "random", "ideas", "dm-ann-bob"]);
        assert_eq!(rooms[0].jid, "general@muc.waddle.social");
        let flavors: Vec<Flavor> = rooms.iter().map(|room| room.flavor).collect();
        assert_eq!(
            flavors,
            [Flavor::Plain, Flavor::Plain, Flavor::Forum, Flavor::Group]
        );
    }

    #[test]
    fn an_unnamed_group_dm_is_called_a_group_chat() {
        let mut group = channel("", 0, true);
        group.room_jid = "g1@muc.waddle.social".into();
        let rooms = rooms_from(WaddleTopology {
            spaces: Vec::new(),
            channels: vec![group],
            bookmarks_loaded: true,
        });
        assert_eq!(rooms[0].name, "Group chat");
    }

    #[test]
    fn arrivals_and_archive_rows_record_cards_and_stickers() {
        use waddle_xmpp_client_ffi::WaddleLinkPreview;
        let preview = WaddleLinkPreview {
            original_url: "https://example.com/post".into(),
            normalized_url: None,
            title: Some("A post".into()),
            description: None,
            image: None,
            video: None,
            player_embed: None,
            remote_media_unavailable: false,
        };
        let mut room = wire("cards@muc.waddle.social/ann", "groupchat", "see it");
        room.stanza_ids = vec![stanza_id("c1", "cards@muc.waddle.social")];
        room.link_previews = vec![preview.clone()];
        arrival(room, &me()).expect("a room message");
        let found = media_index::lookup("cards@muc.waddle.social", "c1").expect("recorded");
        assert_eq!(found.cards[0].title.as_deref(), Some("A post"));
        assert!(!found.sticker);

        let mut direct = wire("ann@waddle.social/pda", "chat", "😘");
        direct.origin_id = Some("d1".into());
        direct.is_sticker = true;
        direct.sticker_pack = Some(WaddleStickerRef {
            pack_id: "pack-1".into(),
            pack_jid: None,
            pack_node: None,
        });
        arrival(direct, &me()).expect("a direct message");
        let found = media_index::lookup("ann@waddle.social", "d1").expect("recorded");
        assert!(found.sticker);
        assert_eq!(found.pack.expect("pack").pack_id, "pack-1");

        let mut row = archived(None);
        row.mam_id = "a1".into();
        row.link_previews = vec![preview];
        let conversation: BareJid = "general@muc.waddle.social".parse().expect("jid");
        archived_from(row, &conversation, Kind::Room, &me()).expect("a row");
        assert!(media_index::lookup("general@muc.waddle.social", "a1").is_some());

        let plain = wire("plain@muc.waddle.social/ann", "groupchat", "hi");
        arrival(plain, &me()).expect("a room message");
        assert!(media_index::lookup("plain@muc.waddle.social", "m1").is_none());
    }

    #[test]
    fn room_messages_trust_only_the_rooms_stanza_id() {
        let mut message = wire("general@muc.waddle.social/ann", "groupchat", "hi");
        message.stanza_ids = vec![
            stanza_id("forged", "ann@waddle.social"),
            stanza_id("s1", "general@muc.waddle.social"),
        ];
        let arrival = arrival(message.clone(), &me()).expect("a room message");
        assert_eq!(arrival.conversation, "general@muc.waddle.social");
        assert_eq!(arrival.kind, Kind::Room);
        assert_eq!(arrival.message.stanza_id.as_deref(), Some("s1"));
        assert_eq!(arrival.message.reference_id.as_deref(), Some("s1"));
        assert_eq!(arrival.message.sender, "ann");
        assert!(!arrival.message.own);

        message.stanza_ids = vec![stanza_id("forged", "ann@waddle.social")];
        let arrival = super::arrival(message, &me()).expect("a room message");
        assert_eq!(arrival.message.stanza_id, None);
        assert_eq!(arrival.message.reference_id, None);
    }

    #[test]
    fn only_the_room_itself_can_moderate() {
        let mut from_room = wire("general@muc.waddle.social", "groupchat", "");
        from_room.moderation_target_id = Some("s1".into());
        let arrival = arrival(from_room, &me()).expect("a moderation");
        assert_eq!(arrival.message.moderates_id.as_deref(), Some("s1"));

        let mut from_occupant = wire("general@muc.waddle.social/mallory", "groupchat", "x");
        from_occupant.moderation_target_id = Some("s1".into());
        let arrival = super::arrival(from_occupant, &me()).expect("a room message");
        assert_eq!(arrival.message.moderates_id, None);
    }

    #[test]
    fn mentions_of_me_or_the_room_count_but_not_my_own() {
        let mut message = wire("general@muc.waddle.social/ann", "groupchat", "@david hi");
        message.mention_uris = vec!["xmpp:david@waddle.social".into()];
        assert!(arrival(message, &me()).expect("arrival").mentions_me);

        // RFC 5122: the localpart is percent-encoded.
        let mut encoded = wire("general@muc.waddle.social/ann", "groupchat", "@david hi");
        encoded.mention_uris = vec!["xmpp:d%61vid@waddle.social/phone".into()];
        assert!(arrival(encoded, &me()).expect("arrival").mentions_me);

        let mut everyone = wire("general@muc.waddle.social/ann", "groupchat", "@here");
        everyone.timestamp = None;
        everyone.broadcast_mention = Some("here".into());
        assert!(arrival(everyone, &me()).expect("arrival").mentions_me);

        // XEP-0513: a delayed `@here` reaches nobody; `@everyone` still does.
        let mut late = wire("general@muc.waddle.social/ann", "groupchat", "@here");
        late.broadcast_mention = Some("here".into());
        assert!(!arrival(late, &me()).expect("arrival").mentions_me);
        let mut late = wire("general@muc.waddle.social/ann", "groupchat", "@everyone");
        late.broadcast_mention = Some("everyone".into());
        assert!(arrival(late, &me()).expect("arrival").mentions_me);

        let mut own = wire("general@muc.waddle.social/david", "groupchat", "@here");
        own.broadcast_mention = Some("here".into());
        assert!(!arrival(own, &me()).expect("arrival").mentions_me);
    }

    #[test]
    fn archived_mentions_skip_here_and_decode_the_uri() {
        let me = me().bare;
        let uris = |uri: &str| vec![uri.to_string()];
        assert!(!mentions(Some("here"), &[], &me, true));
        assert!(mentions(Some("everyone"), &[], &me, true));
        assert!(mentions(
            None,
            &uris("xmpp:d%61vid@waddle.social"),
            &me,
            true
        ));
        assert!(!mentions(None, &uris("xmpp:ann@waddle.social"), &me, true));
        assert!(!mentions(None, &uris("david@waddle.social"), &me, false));
    }

    #[test]
    fn direct_messages_land_with_the_peer_both_ways() {
        let incoming =
            arrival(wire("ann@waddle.social/phone", "chat", "hey"), &me()).expect("a DM");
        assert_eq!(incoming.conversation, "ann@waddle.social");
        assert_eq!(incoming.kind, Kind::Direct);
        assert_eq!(incoming.message.sender, "ann");
        assert_eq!(incoming.message.reference_id.as_deref(), Some("o1"));

        // A carbon of a send from another of my devices.
        let mut sent = wire("david@waddle.social/desktop", "chat", "hey back");
        sent.to = Some("ann@waddle.social".into());
        sent.carbon = Some(WaddleCarbonDirection::Sent);
        let sent = arrival(sent, &me()).expect("a DM");
        assert_eq!(sent.conversation, "ann@waddle.social");
        assert!(sent.message.own);
        assert_eq!(sent.message.sender, "david");

        // Room private messages are room traffic, not DMs.
        let mut private = wire("general@muc.waddle.social/ann", "chat", "psst");
        private.muc_user = true;
        assert_eq!(arrival(private, &me()), None);
    }

    #[test]
    fn messages_held_while_away_are_marked_delayed() {
        let held = wire("ann@waddle.social/phone", "chat", "while you were out");
        assert!(arrival(held, &me()).expect("a DM").delayed);
        let mut live = wire("ann@waddle.social/phone", "chat", "now");
        live.timestamp = None;
        assert!(!arrival(live, &me()).expect("a DM").delayed);
    }

    #[test]
    fn replies_lose_their_fallback_quote() {
        let mut message = wire(
            "general@muc.waddle.social/ann",
            "groupchat",
            "> bob wrote:\n> hi\nhello",
        );
        message.reply_to_id = Some("s0".into());
        message.reply_to_sender = Some("general@muc.waddle.social/bob".into());
        message.reply_fallback_start = Some(0);
        message.reply_fallback_end = Some(18);
        let arrival = arrival(message, &me()).expect("arrival");
        assert_eq!(arrival.message.body.as_deref(), Some("hello"));
        assert_eq!(
            arrival.message.reply_to,
            Some(ReplyTo {
                id: "s0".into(),
                sender: Some("bob".into())
            })
        );
    }

    #[test]
    fn plain_replies_are_recorded_without_their_fallback() {
        let mut message = wire(
            "pinned-reply@muc.waddle.social/ann",
            "groupchat",
            "> bob wrote:\n> hi\nhello",
        );
        message.reply_to_id = Some("s0".into());
        message.reply_fallback_start = Some(0);
        message.reply_fallback_end = Some(18);
        arrival(message, &me()).expect("arrival");
        assert_eq!(
            markup::recorded("pinned-reply@muc.waddle.social", "o1"),
            Some(("hello".to_string(), Vec::new()))
        );
    }

    #[test]
    fn dm_conversations_come_from_the_inbox_newest_first() {
        let entry = |partner: &str, kind: &str, updated: i64| WaddleInboxEntry {
            partner: partner.into(),
            kind: kind.into(),
            last_stanza_id: None,
            last_updated: Some(updated),
            unread: 0,
            preview: None,
            thread_id: None,
            thread_title: None,
            reply_count: None,
            author: None,
        };
        let direct = direct_from(&[
            entry("ann@waddle.social", "direct", 1),
            entry("general@muc.waddle.social", "muc", 9),
            entry("bob@waddle.social", "direct", 5),
        ]);
        let names: Vec<&str> = direct.iter().map(|dm| dm.name.as_str()).collect();
        assert_eq!(names, ["bob", "ann"]);
    }

    #[test]
    fn replies_name_the_quoted_author() {
        let quote = |own: bool, sender: &str| Quote {
            id: "q".into(),
            sender: sender.into(),
            own,
            text: "hi".into(),
        };
        let room = "general@muc.waddle.social";
        assert_eq!(
            reply_author(Kind::Room, room, &quote(false, "ann"), &me()),
            "general@muc.waddle.social/ann"
        );
        let peer = "ann@waddle.social";
        assert_eq!(
            reply_author(Kind::Direct, peer, &quote(false, "ann"), &me()),
            peer
        );
        assert_eq!(
            reply_author(Kind::Direct, peer, &quote(true, "david"), &me()),
            "david@waddle.social"
        );
    }

    #[test]
    fn archived_room_messages_carry_the_real_author_when_exposed() {
        let room: BareJid = "general@muc.waddle.social".parse().expect("jid");
        // Someone else now holding the nick "david" is not the user.
        let other = archived_from(
            archived(Some("mallory@waddle.social/x")),
            &room,
            Kind::Room,
            &me(),
        )
        .expect("a message");
        assert!(!other.own);
        assert_eq!(other.author_id.as_deref(), Some("mallory@waddle.social"));
        assert_eq!(other.reference_id.as_deref(), Some("s1"));

        let mine = archived_from(
            archived(Some("david@waddle.social/linux")),
            &room,
            Kind::Room,
            &me(),
        )
        .expect("a message");
        assert!(mine.own);
        let anonymous = archived_from(archived(None), &room, Kind::Room, &me()).expect("a message");
        assert!(anonymous.own, "falls back to the nick");
        assert_eq!(anonymous.author_id, None);
    }

    #[test]
    fn only_room_sends_resolve_broadcasts() {
        let ann = [Mentionable {
            nick: "ann".into(),
            jid: "ann@waddle.social".into(),
            display_name: Some("Ann Lee".into()),
        }];
        let room = mention_directory(Kind::Room, &ann).expect("a room directory");
        assert!(room.broadcasts);
        assert_eq!(room.targets[0].label, "ann");
        assert_eq!(room.targets[0].jid, "ann@waddle.social");
        assert_eq!(room.targets[0].display_name.as_deref(), Some("Ann Lee"));
        let direct = mention_directory(Kind::Direct, &ann).expect("a DM directory");
        assert!(!direct.broadcasts);
        assert_eq!(direct.targets, room.targets);
    }

    #[test]
    fn directory_entries_become_mentionable_by_bare_jid_and_username() {
        let entry = |jid: &str, username: &str| WaddleUserSearchEntry {
            jid: jid.into(),
            username: username.into(),
            display_name: Some("Ann Lee".into()),
        };
        let people = directory_people(vec![
            entry("ann@waddle.social/phone", " ann "),
            entry("not a jid@", "bad"),
            entry("blank@waddle.social", "  "),
            entry("spaced@waddle.social", "two words"),
        ]);
        assert_eq!(
            people,
            [Mentionable {
                nick: "ann".into(),
                jid: "ann@waddle.social".into(),
                display_name: Some("Ann Lee".into()),
            }]
        );
    }

    #[test]
    fn timestamps_parse_rfc3339_to_utc_millis() {
        assert_eq!(timestamp_ms(Some("1970-01-01T00:00:01+00:00")), 1000);
        assert_eq!(timestamp_ms(Some("1970-01-01T01:00:01+01:00")), 1000);
    }

    fn judgment(room: &str) -> waddle_xmpp_client_ffi::WaddleSafetyScoresFastening {
        waddle_xmpp_client_ffi::WaddleSafetyScoresFastening {
            target_origin_id: "o1".into(),
            target_stanza_id: "s1".into(),
            target_stanza_by: room.into(),
            source_revision_id: "s1".into(),
            scores: waddle_xmpp_client_ffi::WaddleSafetyScores {
                model_version: "jev-v1".into(),
                scores: vec![],
            },
        }
    }

    #[test]
    fn live_threads_preserve_parent_in_rooms_and_dms() {
        for (from, kind) in [
            ("general@muc.waddle.social/ann", "groupchat"),
            ("ann@waddle.social/phone", "chat"),
        ] {
            let mut message = wire(from, kind, "a child reply");
            message.thread = Some("child".into());
            message.parent_thread_id = Some("outer".into());
            let arrived = arrival(message, &me()).expect("message");
            assert_eq!(
                arrived.thread,
                Some(Thread {
                    id: "child".into(),
                    parent: Some("outer".into())
                })
            );
        }
    }

    #[test]
    fn archive_pages_preserve_thread_metadata_and_the_unfiltered_cursor() {
        let room: BareJid = "general@muc.waddle.social".parse().expect("jid");
        let mut reply = archived(None);
        reply.thread = Some("child".into());
        reply.parent_thread_id = Some("outer".into());
        let page = history_page(
            waddle_xmpp_client_ffi::WaddleMamPage {
                messages: vec![reply],
                first_id: Some("cursor".into()),
                last_id: None,
                is_complete: false,
            },
            &room,
            Kind::Room,
            &me(),
        );
        assert_eq!(page.messages.len(), 1);
        assert_eq!(
            page.messages[0]
                .thread
                .as_ref()
                .map(|thread| thread.id.as_str()),
            Some("child")
        );
        assert_eq!(
            page.messages[0]
                .thread
                .as_ref()
                .and_then(|thread| thread.parent.as_deref()),
            Some("outer")
        );
        assert_eq!(page.first_id.as_deref(), Some("cursor"));
        assert!(!page.complete);

        let empty = history_page(
            waddle_xmpp_client_ffi::WaddleMamPage {
                messages: vec![],
                first_id: Some("next-empty-page".into()),
                last_id: None,
                is_complete: false,
            },
            &room,
            Kind::Room,
            &me(),
        );
        assert_eq!(empty.first_id.as_deref(), Some("next-empty-page"));
        assert!(!empty.complete);
    }

    #[test]
    fn judgments_require_bare_room_authority_live_and_archived() {
        let room: BareJid = "general@muc.waddle.social".parse().expect("jid");
        let mut score = wire(room.as_str(), "groupchat", "");
        score.safety_scores = Some(judgment(room.as_str()));
        let arrived = arrival(score.clone(), &me()).expect("bare-room scores");
        assert!(arrived.message.safety_scores.is_some());
        assert_eq!(arrived.thread, None);
        score.from = Some(format!("{room}/mallory"));
        assert!(arrival(score.clone(), &me())
            .expect("occupant content")
            .message
            .safety_scores
            .is_none());
        score.from = Some(room.to_string());
        score.safety_scores = Some(judgment("other@muc.waddle.social"));
        assert!(arrival(score, &me()).is_none());

        let mut score = archived(None);
        score.from = Some(room.to_string());
        score.safety_scores = Some(judgment(room.as_str()));
        assert!(archived_from(score.clone(), &room, Kind::Room, &me())
            .expect("scores")
            .safety_scores
            .is_some());
        score.from = Some("other@muc.waddle.social".into());
        assert!(archived_from(score, &room, Kind::Room, &me()).is_none());
    }

    #[test]
    fn original_room_content_carries_verified_judgment_identity() {
        let room: BareJid = "general@muc.waddle.social".parse().expect("jid");
        let mut live = wire("general@muc.waddle.social/ann", "groupchat", "question?");
        live.stanza_ids = vec![stanza_id("s1", room.as_str())];
        let target = arrival(live, &me())
            .expect("message")
            .message
            .score_target
            .expect("identity");
        assert_eq!(target.origin_id, "o1");
        assert_eq!(target.stanza_id, "s1");
        assert_eq!(target.stanza_by, room);
        let target = archived_from(archived(None), &room, Kind::Room, &me())
            .expect("message")
            .score_target
            .expect("archive identity");
        assert_eq!(target.stanza_id, "s1");
    }
}
