//! Host-owned authority for a single started observation. The WASM resource
//! never exposes its key representation and each use rechecks durable authority.
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use waddle_extensions::host_tools::{
    ExtensionDeliveryCapability, HostToolError, HostToolErrorCode, InvocationContext,
    InvocationKind,
};
use waddle_extensions::{DisplayText, RoomMessageSource};
use waddle_xmpp::ingress::DeliveryKey;

use crate::ingress_uow::{IngressUowError, ObservationWork, RoomObservationRepository, Settle};
use crate::server::routes::websocket::WebSocketState;

pub(super) struct ObservationDeliveryCapability {
    state: Weak<WebSocketState>,
    work: ObservationWork,
    key: DeliveryKey,
}

impl ObservationDeliveryCapability {
    pub(super) fn new(state: &Arc<WebSocketState>, work: &ObservationWork) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::downgrade(state),
            work: work.clone(),
            key: work.delivery_key(),
        })
    }
}

fn unavailable() -> HostToolError {
    HostToolError {
        code: HostToolErrorCode::TemporaryFailure,
        message: DisplayText::try_new("observation delivery authority is unavailable")
            .expect("static error"),
    }
}

fn denied() -> HostToolError {
    HostToolError::denied(
        DisplayText::try_new("observation delivery authority is no longer current")
            .expect("static denial"),
    )
}

#[async_trait]
impl ExtensionDeliveryCapability for ObservationDeliveryCapability {
    async fn validate(
        &self,
        context: &InvocationContext,
        source: &RoomMessageSource,
    ) -> Result<(), HostToolError> {
        if context.kind != InvocationKind::RoomMessageObserve
            || context.plugin_id != self.work.subscription.plugin
            || context.source_room.as_ref() != Some(&self.work.subscription.room)
            || source != &self.work.source
            || self.key != self.work.delivery_key()
        {
            return Err(denied());
        }
        let state = self.state.upgrade().ok_or_else(denied)?;
        let authority = state.ingress_of(&self.work.subscription.room);
        if authority.observation_cancellation().is_cancelled() {
            return Err(denied());
        }
        let work = self.work.clone();
        // The transaction commits on every path that does not fail, as the
        // validation it replaced did.
        let valid = authority
            .observation_write(move |write| {
                RoomObservationRepository::validate_started_in_write(
                    write.transaction_mut(),
                    &work,
                    crate::time::now_ms(),
                )
                .map(Settle::Commit)
                .map_err(IngressUowError::from)
            })
            .await
            .map_err(|_| unavailable())?;
        if valid {
            Ok(())
        } else {
            Err(denied())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sha2::{Digest, Sha256};
    use waddle_extensions::{
        ConfiguredRoomObserver, ObservationGeneration, PluginId, RoomObservationScope,
        Sha256Digest, WaddleId,
    };
    use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, SemanticDigest};
    use waddle_xmpp_core::xep0359::{add_origin_id, add_stanza_id, StanzaId};
    use xmpp_parsers::message::{Lang, Message, MessageType};

    use crate::ingress::test_support::IngressFixture;
    use crate::ingress_uow::{
        initialize_room_observations, CanonicalMessageRepository, CapturedRoomSource,
        EffectIntentRepository, ObservationRepo, ObservationTx,
    };

    async fn fixture() -> (
        IngressFixture,
        Arc<WebSocketState>,
        ObservationWork,
        InvocationContext,
    ) {
        let fixture = IngressFixture::sqlite().await;
        initialize_room_observations(&fixture.db)
            .await
            .expect("schema");
        let state = crate::server::routes::websocket::tests::create_test_websocket_state_with_durable_ingress(&fixture).await;
        // A room of the fixture's tenant: an address at no served tenant
        // resolves to the closed ingress authority, which admits nothing.
        let room = "room@muc.example.com".parse().expect("room");
        let sender: jid::BareJid = "author@example.com".parse().expect("sender");
        let observer = ConfiguredRoomObserver {
            plugin: PluginId::try_new("capability-fixture").expect("plugin"),
            generation: ObservationGeneration::try_new(1).expect("generation"),
            identity: Sha256Digest::try_new("a".repeat(64)).expect("identity"),
            scope: RoomObservationScope::Rooms(vec![room]),
            max_concurrent: 1,
        };
        let subscription =
            super::super::subscription(&observer, "room@muc.example.com".parse().expect("room"));
        let mut message = Message::new(Some(subscription.room.clone().into()));
        message.type_ = MessageType::Groupchat;
        message.from = Some("room@muc.example.com/author".parse().expect("occupant"));
        message.bodies.insert(Lang::new(), "body".into());
        add_origin_id(&mut message, "origin");
        add_stanza_id(
            &mut message,
            &StanzaId::new("stanza", subscription.room.clone().into()),
        );
        let intent = IngressEffectIntent::RoomObserver {
            room: subscription.room.clone(),
            requester: sender.clone(),
            sender: "room@muc.example.com/author".parse().expect("occupant"),
            plugin: subscription.plugin.clone(),
            generation: subscription.generation,
            identity: subscription.identity.clone(),
            correction_target: None,
        };
        let key = MessageKey::new();
        let now = Utc::now();
        let (capture_room, capture_subscription) = (message, subscription.clone());
        fixture
            .uow
            .write_command_default(move |write| {
                let tx = write.transaction_mut();
                CanonicalMessageRepository::record_message_in_write(
                    tx,
                    key,
                    &SemanticDigest::from_storage(1, Sha256::digest(b"body").into())
                        .expect("digest"),
                    None,
                )?;
                RoomObservationRepository::sync_configured_in_write(
                    tx,
                    &capture_subscription.room.domain().to_owned(),
                    &[observer],
                    now.timestamp_millis(),
                )?;
                EffectIntentRepository::reconcile_in_write(
                    tx,
                    key,
                    std::slice::from_ref(&intent),
                    false,
                )?;
                RoomObservationRepository::capture_in_write(
                    tx,
                    CapturedRoomSource {
                        key,
                        room: &capture_subscription.room,
                        message: &capture_room,
                        sender: &sender,
                        intents: &[intent],
                        observed_at: now,
                        correction_target: None,
                    },
                )?;
                Ok(Settle::Commit(()))
            })
            .await
            .expect("seed");
        let mut tx = ObservationTx::begin(&fixture.uow).await.expect("start");
        let work = ObservationRepo::claim(&mut tx, &subscription, now.timestamp_millis())
            .await
            .expect("claim")
            .expect("work");
        assert!(
            ObservationRepo::start(&mut tx, &work, now.timestamp_millis())
                .await
                .expect("start")
        );
        tx.commit().await.expect("start commit");
        let context = InvocationContext {
            tenant_id: None,
            waddle_id: WaddleId::try_new("test-observation").expect("context"),
            plugin_id: subscription.plugin,
            requester: None,
            source_room: Some(subscription.room),
            kind: InvocationKind::RoomMessageObserve,
            provider_room_grants: Vec::new(),
        };
        (fixture, state, work, context)
    }

    #[tokio::test]
    async fn capability_rechecks_context_source_lease_and_generation() {
        let (fixture, state, work, context) = fixture().await;
        let capability = ObservationDeliveryCapability::new(&state, &work);
        assert!(capability.validate(&context, &work.source).await.is_ok());
        let mut wrong = context.clone();
        wrong.plugin_id = PluginId::try_new("different-plugin").expect("plugin");
        assert!(capability.validate(&wrong, &work.source).await.is_err());
        let mut source = work.source.clone();
        source.revision = waddle_extensions::MessageRevision::new(1);
        assert!(capability.validate(&context, &source).await.is_err());
        fixture
            .execute(
                "UPDATE extension_room_observation_work SET lease_id = ? WHERE id = ?",
                crate::db_params![uuid::Uuid::now_v7().to_string(), work.id.to_string()],
            )
            .await;
        assert!(capability.validate(&context, &work.source).await.is_err());
        fixture
            .execute(
                "UPDATE extension_room_observation_work SET lease_id = ? WHERE id = ?",
                crate::db_params![work.lease.to_string(), work.id.to_string()],
            )
            .await;
        assert!(capability.validate(&context, &work.source).await.is_ok());
        fixture
            .execute("UPDATE extension_room_observers SET generation = 2", ())
            .await;
        assert!(capability.validate(&context, &work.source).await.is_err());
        assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
        fixture.close().await;
    }

    #[tokio::test]
    async fn capability_rejects_expiry_and_retraction_before_provider_reentry() {
        let (fixture, state, work, context) = fixture().await;
        let capability = ObservationDeliveryCapability::new(&state, &work);
        fixture
            .execute(
                "UPDATE extension_room_observation_work SET lease_until_ms = 0 WHERE id = ?",
                crate::db_params![work.id.to_string()],
            )
            .await;
        assert!(capability.validate(&context, &work.source).await.is_err());
        fixture
            .execute(
                "UPDATE extension_room_observation_work SET lease_until_ms = ? WHERE id = ?",
                crate::db_params![crate::time::now_ms() + 180_000, work.id.to_string()],
            )
            .await;
        assert!(capability.validate(&context, &work.source).await.is_ok());
        fixture
            .execute("UPDATE extension_room_sources SET retracted = 1", ())
            .await;
        assert!(capability.validate(&context, &work.source).await.is_err());
        assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
        fixture.close().await;
    }
}
