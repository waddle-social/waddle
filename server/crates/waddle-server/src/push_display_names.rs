//! Published room and PEP lookups for rich push notifications.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use jid::{BareJid, Jid};
use minidom::Element;
use waddle_xmpp::muc::room_actor::GetConfig;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::muc::{MucDurableStore, RoomConfig};
use waddle_xmpp::push::names::{DisplayName, PushNames};
use waddle_xmpp::xep::xep0292::{is_vcard4_element, parse_vcard4, PEP_NODE_VCARD4};
use waddle_xmpp_core::xep0359::StanzaId;
use xmpp_parsers::message::MessageType;

use crate::auth::local_account_jid_exists;
use crate::notification_outbox::{PushDisplayNameRequest, PushDisplayNameResolver};
use crate::pubsub_authz::{pep_read_decision, ContactDirectory, ReadDecision};
use crate::server::routes::websocket::WebSocketState;

/// Resolves the names a push shows from what the owning tenant published.
/// Each lookup finds its tenant from the account or room it names and reads
/// that tenant's archive, PEP store, database and room registry.
pub(crate) struct PublishedPushDisplayNameResolver {
    state: Weak<WebSocketState>,
    durable_rooms: Option<Arc<dyn MucDurableStore>>,
}

impl PublishedPushDisplayNameResolver {
    pub(crate) fn new(state: &Arc<WebSocketState>) -> Self {
        Self {
            state: Arc::downgrade(state),
            durable_rooms: None,
        }
    }

    async fn account_name(
        state: &WebSocketState,
        sender: &BareJid,
        recipient: &BareJid,
    ) -> Option<DisplayName> {
        // A sender at no served tenant has no account here to name.
        let tenant = state.tenant_of(sender)?;
        let db_pool = state.db_of(sender);
        let pubsub = crate::server::tenant_sweeps::pubsub_storage_of(state, sender);
        let local_domain = tenant.account_domain().clone();
        if !local_account_jid_exists(db_pool.global_actor(), sender, local_domain.as_str())
            .await
            .ok()?
        {
            return None;
        }
        let contacts = ContactDirectory::new(&db_pool);
        if pep_read_decision(&pubsub, &contacts, sender, PEP_NODE_VCARD4, recipient)
            .await
            .ok()?
            != ReadDecision::Allowed
        {
            return None;
        }
        let item = pubsub
            .get_items(sender, PEP_NODE_VCARD4, Some(1), &[])
            .await
            .ok()?
            .into_iter()
            .next()?;
        if item.publisher.as_ref() != Some(sender) {
            return None;
        }
        let vcard = item.payload_xml?.parse::<Element>().ok()?;
        if !is_vcard4_element(&vcard) {
            return None;
        }
        let vcard = parse_vcard4(&vcard);
        vcard
            .full_name
            .as_deref()
            .and_then(DisplayName::parse)
            .or_else(|| vcard.nickname.as_deref().and_then(DisplayName::parse))
    }

    async fn room_config(&self, state: &WebSocketState, room: &BareJid) -> Option<RoomConfig> {
        if let Some(store) = &self.durable_rooms {
            if let Ok(Some(config)) = store.load_published_room_config(room).await {
                return Some(config);
            }
        }
        // Standalone and non-persistent rooms only have a live config.
        let actor = state
            .room_registry_of(room)
            .ask(GetRoom {
                room_jid: room.clone(),
            })
            .await
            .ok()??;
        actor.ask(GetConfig).await.ok()
    }

    async fn archived_room_sender(
        state: &WebSocketState,
        room: &BareJid,
        occupant: &Jid,
        stanza_id: &StanzaId,
    ) -> Option<BareJid> {
        if stanza_id.by != *room || occupant.resource().is_none() {
            return None;
        }
        // The room-issued stanza ID is the archive primary key. The archive
        // snapshot records the author at message time, even after nick reuse.
        let message = state
            .mam_storage_of(room)
            .get_message(stanza_id.as_str())
            .await
            .ok()??;
        if message.to != stanza_id.by
            || message.from != *occupant
            || message.message_type != MessageType::Groupchat
        {
            return None;
        }
        // Waddle rooms are non-anonymous. If that changes, require permission
        // to see real JIDs before using the room-authored sender snapshot.
        Some(message.rich?.muc_sender?.jid.to_bare())
    }
}

#[async_trait]
impl PushDisplayNameResolver for PublishedPushDisplayNameResolver {
    async fn resolve(&self, request: PushDisplayNameRequest<'_>) -> PushNames {
        let PushDisplayNameRequest {
            recipient,
            conversation,
            sender,
            class,
            archive_stanza_id,
        } = request;
        let Some(state) = self.state.upgrade() else {
            return PushNames::default();
        };
        let state = state.as_ref();
        if !class.is_room() {
            return PushNames {
                sender: Self::account_name(state, &sender.to_bare(), recipient).await,
                room: None,
            };
        }
        let room = self
            .room_config(state, conversation)
            .await
            .and_then(|config| DisplayName::parse(&config.name));
        let sender = match archive_stanza_id {
            Some(stanza_id) => {
                match Self::archived_room_sender(state, conversation, sender, &stanza_id).await {
                    Some(account) => Self::account_name(state, &account, recipient).await,
                    None => None,
                }
            }
            None => None,
        };
        PushNames { sender, room }
    }
}
